//! Async process runner with streaming line callbacks, total and idle timeouts,
//! cross-platform process-tree termination, and interactive prompt/stall detection.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::error::Result;

const PROMPT_GRACE_SECS: u64 = 5;
const MAX_PENDING_LINE_BYTES: usize = 64 * 1024;
const POST_EXIT_DRAIN_MS: u64 = 250;

#[cfg(unix)]
struct UnixProcessGuard {
    pid: Option<u32>,
    is_pgroup_leader: bool,
    terminating_tree: Option<super::unix::UnixProcessTree>,
}

#[cfg(unix)]
impl UnixProcessGuard {
    fn disarm(&mut self) {
        self.pid = None;
        self.terminating_tree = None;
    }
}

#[cfg(unix)]
impl Drop for UnixProcessGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.pid {
            let tree = self.terminating_tree.take().or_else(|| {
                super::unix::UnixProcessTree::new(pid, self.is_pgroup_leader)
            });
            if let Some(mut tree) = tree {
                tree.collect_descendants(true);
                tree.signal(libc::SIGKILL, true);
            }
        }
    }
}

const PROMPT_SIGNATURES: &[&str] = &[
    "password:",
    "password for ",
    "[y/n]",
    "[y/n]?",
    "enter passphrase",
    "gum confirm",
    "press any key",
    "proceed with installation?",
    "sudo: a password is required",
    "sudo: a terminal is required",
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
    let owned_args: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
    let opts = RunOptions {
        cwd: None,
        env: Vec::new(),
        timeout_secs,
        idle_timeout_secs: None,
        max_bytes,
        interactive: false,
        detach_tty: true,
        detect_prompts: false,
    };
    run_command(program, &owned_args, &opts, None).await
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

    let mut child = cmd.spawn()?;
    #[cfg(unix)]
    let mut process_guard = UnixProcessGuard {
        pid: child.id(),
        is_pgroup_leader,
        terminating_tree: None,
    };

    #[cfg(windows)]
    let job_guard = child.id().and_then(super::windows::attach_job_object);

    if opts.interactive {
        let mut timed_out = false;
        let exit_code = if opts.timeout_secs > 0 {
            match tokio::time::timeout(Duration::from_secs(opts.timeout_secs), child.wait()).await {
                Ok(Ok(status)) => {
                    #[cfg(unix)]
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
                        job_guard.as_ref(),
                    )
                    .await;
                    -1
                }
            }
        } else {
            let status = child.wait().await?;
            #[cfg(unix)]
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

    let mut out_buf = [0u8; 4096];
    let mut err_buf = [0u8; 4096];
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
    let mut prompt_candidate: Option<(String, tokio::time::Instant)> = None;
    let mut post_exit_deadline: Option<tokio::time::Instant> = None;

    let mut child_status: Option<std::process::ExitStatus> = None;
    let mut timed_out = false;
    let mut idle_timed_out = false;
    let mut prompt_detected: Option<String> = None;

    loop {
        if child_status.is_some() && stdout_pipe.is_none() && stderr_pipe.is_none() {
            break;
        }

        let idle_deadline = if child_status.is_none() {
            idle_duration.map(|d| last_activity + d)
        } else {
            None
        };
        let prompt_deadline = if child_status.is_none() {
            prompt_candidate.as_ref().map(|(_, d)| *d)
        } else {
            None
        };

        tokio::select! {
            res = read_pipe(&mut stdout_pipe, &mut out_buf), if stdout_pipe.is_some() => {
                match res {
                    Ok(0) | Err(_) => {
                        flush_pending_line(&mut out_pending, false, &on_line);
                        stdout_pipe = None;
                    }
                    Ok(n) => {
                        let chunk = &out_buf[..n];
                        last_activity = tokio::time::Instant::now();
                        append_capped(&mut stdout_acc, chunk, opts.max_bytes);
                        append_capped(&mut combined_acc, chunk, opts.max_bytes);
                        process_stream_chunk(
                            chunk,
                            false,
                            &mut out_pending,
                            &on_line,
                            opts.detect_prompts,
                            &mut prompt_candidate,
                        );
                    }
                }
            }
            res = read_pipe(&mut stderr_pipe, &mut err_buf), if stderr_pipe.is_some() => {
                match res {
                    Ok(0) | Err(_) => {
                        flush_pending_line(&mut err_pending, true, &on_line);
                        stderr_pipe = None;
                    }
                    Ok(n) => {
                        let chunk = &err_buf[..n];
                        last_activity = tokio::time::Instant::now();
                        append_capped(&mut stderr_acc, chunk, opts.max_bytes);
                        append_capped(&mut combined_acc, chunk, opts.max_bytes);
                        process_stream_chunk(
                            chunk,
                            true,
                            &mut err_pending,
                            &on_line,
                            opts.detect_prompts,
                            &mut prompt_candidate,
                        );
                    }
                }
            }
            status = child.wait(), if child_status.is_none() => {
                child_status = Some(status?);
                #[cfg(unix)]
                process_guard.disarm();
                prompt_candidate = None;
                if stdout_pipe.is_some() || stderr_pipe.is_some() {
                    post_exit_deadline =
                        Some(tokio::time::Instant::now() + Duration::from_millis(POST_EXIT_DRAIN_MS));
                }
            }
            _ = sleep_until_opt(total_deadline), if total_deadline.is_some() => {
                timed_out = true;
                break;
            }
            _ = sleep_until_opt(idle_deadline), if idle_deadline.is_some() => {
                idle_timed_out = true;
                break;
            }
            _ = sleep_until_opt(prompt_deadline), if prompt_deadline.is_some() => {
                prompt_detected = prompt_candidate.take().map(|(line, _)| line);
                break;
            }
            _ = sleep_until_opt(post_exit_deadline), if post_exit_deadline.is_some() => {
                break;
            }
        }
    }

    flush_pending_line(&mut out_pending, false, &on_line);
    flush_pending_line(&mut err_pending, true, &on_line);

    let killed = timed_out || idle_timed_out || prompt_detected.is_some();
    if killed {
        terminate_child(
            &mut child,
            #[cfg(unix)]
            &mut process_guard,
            #[cfg(windows)]
            job_guard.as_ref(),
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
        stdout: String::from_utf8_lossy(&stdout_acc).into_owned(),
        stderr: String::from_utf8_lossy(&stderr_acc).into_owned(),
        combined: String::from_utf8_lossy(&combined_acc).into_owned(),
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
    #[cfg(windows)] job_guard: Option<&super::windows::JobGuard>,
) {
    #[cfg(unix)]
    {
        let Some(pid) = process_guard.pid else {
            return;
        };
        process_guard.terminating_tree =
            super::unix::UnixProcessTree::new(pid, process_guard.is_pgroup_leader);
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
            if child.kill().await.is_ok() {
                process_guard.disarm();
            }
            let _ = child.wait().await;
        }
        process_guard.disarm();
    }

    #[cfg(not(unix))]
    {
        #[cfg(windows)]
        if let Some(job) = job_guard {
            job.terminate();
        }
        let _ = child.kill().await;
        let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
    }
}

fn append_capped(dst: &mut Vec<u8>, src: &[u8], max_bytes: usize) {
    if max_bytes == 0 || dst.len() >= max_bytes {
        return;
    }
    let remaining = max_bytes - dst.len();
    let take = src.len().min(remaining);
    dst.extend_from_slice(&src[..take]);
}

fn process_stream_chunk(
    chunk: &[u8],
    is_stderr: bool,
    pending: &mut Vec<u8>,
    on_line: &Option<Arc<dyn Fn(&str, bool) + Send + Sync>>,
    detect_prompts: bool,
    prompt_candidate: &mut Option<(String, tokio::time::Instant)>,
) {
    // New output cancels any previous pending prompt timer; we then re-evaluate
    // the newly arrived chunk and any open partial line.
    *prompt_candidate = None;

    pending.extend_from_slice(chunk);

    let mut last_complete_line: Option<String> = None;
    let mut hard_sudo_prompt: Option<String> = None;

    while let Some(nl_pos) = pending.iter().position(|&b| b == b'\n') {
        let mut raw_line: Vec<u8> = pending.drain(..=nl_pos).collect();
        if raw_line.last() == Some(&b'\n') {
            raw_line.pop();
        }
        if raw_line.last() == Some(&b'\r') {
            raw_line.pop();
        }
        let line = String::from_utf8_lossy(&raw_line).into_owned();
        if let Some(cb) = on_line {
            cb(&line, is_stderr);
        }
        if detect_prompts {
            if let Some(matched) = match_prompt_line(&line) {
                let lower = matched.to_ascii_lowercase();
                if lower.contains("sudo: a password is required")
                    || lower.contains("sudo: a terminal is required")
                {
                    hard_sudo_prompt = Some(matched);
                } else {
                    last_complete_line = Some(matched);
                }
            } else if !line.trim().is_empty() {
                last_complete_line = None;
            }
        }
    }

    if pending.len() > MAX_PENDING_LINE_BYTES {
        flush_pending_line(pending, is_stderr, on_line);
    }

    if detect_prompts {
        let partial_match = if !pending.is_empty() {
            let partial = String::from_utf8_lossy(pending);
            // If carriage-return redraws are present, check the active segment.
            let active = partial.rsplit('\r').next().unwrap_or(&partial);
            match_prompt_line(active)
        } else {
            None
        };

        let matched = hard_sudo_prompt.or(partial_match).or(last_complete_line);
        if let Some(line) = matched {
            *prompt_candidate = Some((
                line,
                tokio::time::Instant::now() + Duration::from_secs(PROMPT_GRACE_SECS),
            ));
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
    let line = String::from_utf8_lossy(pending).into_owned();
    pending.clear();
    if let Some(cb) = on_line {
        cb(&line, is_stderr);
    }
}

fn match_prompt_line(raw: &str) -> Option<String> {
    let cleaned = strip_ansi(raw);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    for sig in PROMPT_SIGNATURES {
        if lower.contains(sig) {
            return Some(trimmed.to_string());
        }
    }
    None
}

fn strip_ansi(input: &str) -> String {
    if !input.contains('\x1b') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
        } else {
            out.push(ch);
        }
    }
    out
}
