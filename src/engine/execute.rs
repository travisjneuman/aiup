//! Stage scheduling, process execution, and fleet event spooling.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};

use crate::error::{AiupError, EXIT_FAILED, EXIT_INTERRUPTED, Result};
use crate::fleet::{EventSink, FleetEvent};
use crate::model::{Action, BulkSummary, ExecutionLane, Installed, Privilege, RebootStatus, Step, Target, ToolResult};
use crate::platform::{self, SudoKeepalive, proc::{RunOptions, run_command, run_read}};
use crate::providers::Provider;
use crate::redact::{sanitize_and_redact, truncate_utf8_bytes};
use crate::timeutil::new_uuid_v4;
use crate::versions::channel_vercmp;

use super::history::RunLog;
use super::plan::{PlannedJob, SCOPED_APT_NOTE, build_plan, package_id, transport};
use super::report::{RUN_SCHEMA, has_real_warning, remap_result, tally};
use super::{EngineContext, RunReport, RunRequest};

struct Progress {
    events: Option<EventSink>,
    log: Option<RunLog>,
    error: Option<AiupError>,
    current: BTreeMap<usize, String>,
    reboot_reasons: BTreeSet<&'static str>,
    winget_results: HashMap<String, WingetResult>,
    verbose: bool,
}

impl Progress {
    fn emit(&mut self, event: FleetEvent) {
        if let Some(events) = &mut self.events {
            if let Err(err) = events.emit(event) {
                self.error.get_or_insert(err);
            }
        }
    }

    fn log_line(&mut self, tool: &str, line: &str, is_stderr: bool) {
        let line = sanitize_and_redact(line);
        if let Some(log) = &mut self.log {
            if let Err(err) = log.line(tool, &line) { self.error.get_or_insert(err); }
        }
        if self.verbose && self.events.is_none() {
            let _ = writeln!(io::stderr().lock(), "[{tool}] {line}");
        }
        if self.events.is_some() {
            self.emit(FleetEvent {
                tool: Some(tool.into()),
                message: Some(line),
                level: Some(if is_stderr { "stderr" } else { "stdout" }.into()),
                ..FleetEvent::new("log")
            });
        }
    }
}

fn progress_lock(progress: &Mutex<Progress>) -> std::sync::MutexGuard<'_, Progress> {
    progress.lock().unwrap_or_else(|err| err.into_inner())
}

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) { self.0.abort(); }
}

async fn stopped(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|&stop| stop).await;
}

pub async fn run_update(ctx: &mut EngineContext, req: &RunRequest) -> Result<RunReport> {
    run_inner(ctx, req, None).await
}

pub(crate) async fn run_planned(ctx: &EngineContext, req: &RunRequest, jobs: Vec<PlannedJob>) -> Result<RunReport> {
    run_inner(ctx, req, Some(jobs)).await
}

async fn run_inner(ctx: &EngineContext, req: &RunRequest, jobs: Option<Vec<PlannedJob>>) -> Result<RunReport> {
    let start = Instant::now();
    let run_id = req.run_id.clone().or_else(|| req.events_jsonl.then(new_uuid_v4));
    let events = run_id.as_deref().map(|id| {
        let mut sink = EventSink::new(&ctx.paths, id)?;
        sink.set_stdout(req.events_jsonl);
        Ok::<_, AiupError>(sink)
    }).transpose()?;
    let ctx = Arc::new(ctx.clone());
    let progress = Arc::new(Mutex::new(Progress {
        events, log: None, error: None, current: BTreeMap::new(),
        reboot_reasons: BTreeSet::new(), winget_results: HashMap::new(),
        verbose: req.verbose && !req.json,
    }));
    progress_lock(&progress).emit(FleetEvent {
        phase: Some("planning".into()),
        ..FleetEvent::new("run_started")
    });
    let (tx, mut rx) = watch::channel(false);
    let signal_sender = tx.clone();
    let _signal = AbortOnDrop(tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() { let _ = signal_sender.send(true); }
    }));
    let heartbeat_progress = Arc::clone(&progress);
    let heartbeat_seconds = ctx.config.heartbeat_seconds.max(1);
    let heartbeat = AbortOnDrop(tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(heartbeat_seconds)).await;
            let mut progress = progress_lock(&heartbeat_progress);
            let current = progress.current.first_key_value().map(|(index, tool)| (*index, tool.clone()));
            let elapsed = start.elapsed().as_secs();
            let (idx, tool) = current.map_or((None, None), |(index, tool)| (Some(index + 1), Some(tool)));
            progress.emit(FleetEvent {
                tool, idx, elapsed_secs: Some(elapsed), ..FleetEvent::new("heartbeat")
            });
        }
    }));

    let result = schedule(&ctx, req, jobs, &progress, &mut rx).await;
    drop(heartbeat);
    let mut progress = progress_lock(&progress);
    match result {
        Ok(mut report) => {
            report.duration = start.elapsed().as_secs();
            if let Some(log) = &mut progress.log {
                report.log = Some(log.path.display().to_string());
                if let Err(err) = log.finish(&ctx, &report) {
                    progress.error.get_or_insert(err);
                }
            }
            if let Some(reboot) = &report.reboot {
                if reboot.needed {
                    progress.emit(FleetEvent {
                        reason: Some(reboot.reason.clone()), ..FleetEvent::new("reboot_needed")
                    });
                }
            }
            if let Some(error) = progress.error.take() {
                if !report.interrupted { report.exit_code = EXIT_FAILED; }
                let note = sanitize_and_redact(&error.to_string());
                if !report.note.is_empty() { report.note.push(' '); }
                report.note.push_str(&format!("Could not finish writing run records. {note}"));
            }
            let count = |status| report.counts.get(status).copied().unwrap_or(0);
            let event = FleetEvent {
                updated: Some(count("updated") + count("installed") + count("self-updated")),
                warnings: Some(report.tools.iter().filter(|tool| tool.warning).count()),
                failed: Some(count("failed")),
                deferred: Some(count("deferred")),
                exit_code: Some(report.exit_code),
                elapsed_secs: Some(report.duration),
                message: Some(report.note.clone()),
                reboot_needed: Some(report.reboot.as_ref().is_some_and(|status| status.needed)),
                ..FleetEvent::new("summary")
            };
            if let Some(events) = &mut progress.events { events.emit(event)?; }
            Ok(report)
        }
        Err(error) => {
            progress.emit(FleetEvent {
                message: Some(error.to_string()), exit_code: Some(error.exit_code()),
                ..FleetEvent::new("run_aborted")
            });
            Err(error)
        }
    }
}

async fn schedule(
    ctx: &Arc<EngineContext>,
    req: &RunRequest,
    jobs: Option<Vec<PlannedJob>>,
    progress: &Arc<Mutex<Progress>>,
    rx: &mut watch::Receiver<bool>,
) -> Result<RunReport> {
    let mut report = RunReport {
        schema: RUN_SCHEMA.into(),
        mode: if req.mode.is_empty() { "update".into() } else { req.mode.clone() },
        platform: ctx.provider_ctx.platform.to_string(),
        ..RunReport::default()
    };
    let jobs = match jobs {
        Some(jobs) => jobs,
        None => tokio::select! {
            biased;
            _ = stopped(rx) => {
                report.interrupted = true;
                report.exit_code = EXIT_INTERRUPTED;
                report.note = "Interrupted during planning.".into();
                return Ok(report);
            }
            jobs = build_plan(ctx, req) => jobs?,
        },
    };
    if !ctx.provider_ctx.dry_run {
        match RunLog::open(&ctx.paths) {
            Ok(log) => progress_lock(progress).log = Some(log),
            Err(err) => { progress_lock(progress).error.get_or_insert(err); }
        }
    }
    #[cfg(target_os = "macos")]
    if !*rx.borrow() && !ctx.provider_ctx.dry_run {
        tokio::select! {
            biased;
            _ = stopped(rx) => {}
            _ = super::cleanup::observe_macos_casks(ctx) => {}
        }
    }
    progress_lock(progress).emit(FleetEvent {
        phase: Some("preparing".into()), total: Some(jobs.len()), ..FleetEvent::new("phase")
    });

    let has_sudo_step = jobs.iter().flat_map(|job| &job.action.steps)
        .any(|step| matches!(step.privilege, Privilege::Sudo | Privilege::HelperSudo));
    let interactive = ctx.provider_ctx.interactive && !req.events_jsonl && !req.json;
    let no_sudo = ctx.provider_ctx.no_sudo || ctx.prefs.sudo == "never";
    let coordinator_ticket = crate::fleet::coordinator_sudo_ticket();
    let keepalive = if coordinator_ticket {
        None
    } else {
        tokio::select! {
            biased;
            _ = stopped(rx) => None,
            keepalive = SudoKeepalive::start(
                no_sudo, interactive && has_sudo_step && ctx.prefs.sudo == "upfront" && !ctx.provider_ctx.dry_run,
            ) => Some(keepalive?),
        }
    };
    let authenticated = coordinator_ticket || keepalive.as_ref().is_some_and(SudoKeepalive::authenticated);
    if ctx.config.brew_prefetch && !ctx.provider_ctx.dry_run && !*rx.borrow() {
        progress_lock(progress).emit(FleetEvent { phase: Some("prefetch".into()), ..FleetEvent::new("phase") });
        tokio::select! {
            biased;
            _ = stopped(rx) => {}
            () = prefetch(ctx, &jobs) => {}
        }
    }

    let run = RunOptionsShared { interactive, authenticated, total: jobs.len() };
    let mut rows: Vec<Option<ToolResult>> = vec![None; jobs.len()];
    let mut system = BTreeMap::new();
    let mut stages = Vec::<(usize, &PlannedJob)>::new();
    let mut last_stage = "";
    for (index, job) in jobs.iter().enumerate() {
        let stage = phase(&job.action.lane);
        if stage != last_stage && !stages.is_empty() {
            execute_stage(ctx, &stages, progress, &mut rows, &mut system, rx, run).await?;
            stages.clear();
        }
        last_stage = stage;
        stages.push((index, job));
    }
    if !stages.is_empty() {
        execute_stage(ctx, &stages, progress, &mut rows, &mut system, rx, run).await?;
    }
    if let Some(keepalive) = keepalive { keepalive.stop().await; }

    if !*rx.borrow() && !ctx.provider_ctx.dry_run && matches!(report.mode.as_str(), "update" | "full" | "core" | "system") {
        progress_lock(progress).emit(FleetEvent { phase: Some("finishing".into()), ..FleetEvent::new("phase") });
        tokio::select! {
            biased;
            _ = stopped(rx) => {}
            reboot = reboot_status(ctx, &jobs) => { report.reboot = reboot; }
        }
    }
    {
        let progress = progress_lock(progress);
        if !progress.reboot_reasons.is_empty() {
            let reboot = report.reboot.get_or_insert_with(RebootStatus::default);
            reboot.needed = true;
            for reason in &progress.reboot_reasons {
                if reboot.reason.contains(*reason) { continue; }
                if !reboot.reason.is_empty() { reboot.reason.push(' '); }
                reboot.reason.push_str(reason);
            }
        }
    }
    if !*rx.borrow() && (ctx.provider_ctx.dry_run || ctx.prefs.system != "auto" || ctx.prefs.mas == "report")
        && matches!(report.mode.as_str(), "update" | "full" | "core" | "system")
    {
        tokio::select! {
            biased;
            _ = stopped(rx) => {}
            pending = super::check::pending_system_updates(ctx) => { report.system_updates = pending; }
        }
    }
    if !*rx.borrow() && !ctx.provider_ctx.dry_run && matches!(report.mode.as_str(), "update" | "full" | "core") {
        tokio::select! {
            biased;
            _ = stopped(rx) => {}
            result = super::cleanup::run_cache_cleanup(ctx) => match result {
                Ok(bytes) => report.freed_bytes = bytes,
                Err(err) => report.note = format!("Cache cleanup stopped. {}", sanitize_and_redact(&err.to_string())),
            }
        }
    }
    if !*rx.borrow() && !ctx.provider_ctx.dry_run && req.tools.is_empty()
        && matches!(report.mode.as_str(), "update" | "full" | "core")
    {
        tokio::select! {
            biased;
            _ = stopped(rx) => {}
            result = super::coverage_diff(ctx, true) => match result {
                Ok(diff) => report.since_last_run = Some(diff),
                Err(err) => {
                    if !report.note.is_empty() { report.note.push(' '); }
                    report.note.push_str(&format!("Could not save coverage. {}", sanitize_and_redact(&err.to_string())));
                }
            }
        }
    }

    report.interrupted = *rx.borrow();
    report.tools = rows.into_iter().zip(jobs).map(|(row, job)| row.unwrap_or_else(|| {
        make_row(&job, "pending", "Not started.")
    })).collect();
    report.counts = tally(report.tools.iter().map(|row| row.result.as_str()));
    report.exit_code = if report.interrupted { EXIT_INTERRUPTED }
        else if report.counts.contains_key("failed") { EXIT_FAILED }
        else { 0 };
    let mut progress = progress_lock(progress);
    if let Some(log) = &mut progress.log {
        for row in &report.tools {
            if let Err(err) = log.line(&row.tool, &format!("{}: {} -> {} {}", row.result, row.before, row.after, row.note)) {
                progress.error.get_or_insert(err);
                break;
            }
        }
    }
    Ok(report)
}

async fn prefetch(ctx: &EngineContext, jobs: &[PlannedJob]) {
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for job in jobs.iter().filter(|job| {
        !job.action.steps.is_empty() && !job.action.target.is_system && job.action.kind != "remove"
    }) {
        groups.entry(job.action.target.channel.clone()).or_default().push(job.action.target.clone());
    }
    let mut tasks = JoinSet::new();
    let permits = Arc::new(tokio::sync::Semaphore::new(ctx.config.check_workers.max(1)));
    for (channel, targets) in groups {
        let Some(provider) = ctx.registry.get(&channel) else { continue };
        let provider_ctx = ctx.provider_ctx.clone();
        let permits = Arc::clone(&permits);
        tasks.spawn(async move {
            if let Ok(_permit) = permits.acquire().await {
                let _ = provider.prefetch(&provider_ctx, &targets).await;
            }
        });
    }
    while tasks.join_next().await.is_some() {}
}

#[derive(Clone, Copy)]
struct RunOptionsShared {
    interactive: bool,
    authenticated: bool,
    total: usize,
}

fn phase(lane: &ExecutionLane) -> &'static str {
    match lane {
        ExecutionLane::System => "system",
        ExecutionLane::Infra => "infra",
        ExecutionLane::User(_) => "user",
        ExecutionLane::TransportLast => "transport-last",
    }
}

async fn execute_stage(
    ctx: &Arc<EngineContext>,
    jobs: &[(usize, &PlannedJob)],
    progress: &Arc<Mutex<Progress>>,
    rows: &mut [Option<ToolResult>],
    system: &mut BTreeMap<String, String>,
    rx: &watch::Receiver<bool>,
    options: RunOptionsShared,
) -> Result<()> {
    let stage = phase(&jobs[0].1.action.lane);
    if *rx.borrow() { return Ok(()); }
    progress_lock(progress).emit(FleetEvent { phase: Some(stage.into()), ..FleetEvent::new("phase") });
    let parallel = stage == "user" && ctx.config.parallel;
    let mut lanes = BTreeMap::<String, Vec<(usize, PlannedJob)>>::new();
    let mut terminal = Vec::new();
    for &(index, job) in jobs {
        if let (true, ExecutionLane::User(lane)) = (parallel, &job.action.lane) {
            let needs_terminal = job.action.steps.iter().any(|step| {
                step.needs_tty || (ctx.prefs.sudo == "prompt"
                    && matches!(step.privilege, Privilege::Sudo | Privilege::HelperSudo))
            });
            if !needs_terminal {
                lanes.entry(lane.clone()).or_default().push((index, job.clone()));
                continue;
            }
        }
        terminal.push((index, job));
    }
    // TTY users run serially before launching background lanes.
    for (index, job) in terminal {
        let row = run_one(ctx, job, index, progress, system, rx.clone(), options).await;
        if let Some(row) = row {
            if job.action.target.is_system {
                system.insert(job.action.target.channel.clone(), row.result.clone());
            }
            rows[index] = Some(row);
        }
    }
    let statuses = Arc::new(system.clone());
    let mut groups = JoinSet::new();
    for lane in lanes.into_values() {
        let (ctx, progress, statuses, rx) = (Arc::clone(ctx), Arc::clone(progress), Arc::clone(&statuses), rx.clone());
        groups.spawn(async move {
            let mut results = Vec::new();
            for (index, job) in lane {
                if let Some(row) = run_one(&ctx, &job, index, &progress, &statuses, rx.clone(), options).await {
                    results.push((index, row));
                }
            }
            results
        });
    }
    while let Some(group) = groups.join_next().await {
        let group = group.map_err(|err| AiupError::Other(format!("Update lane stopped. {err}")))?;
        for (index, row) in group { rows[index] = Some(row); }
    }
    Ok(())
}

async fn run_one(
    ctx: &EngineContext,
    job: &PlannedJob,
    index: usize,
    progress: &Arc<Mutex<Progress>>,
    system: &BTreeMap<String, String>,
    mut rx: watch::Receiver<bool>,
    options: RunOptionsShared,
) -> Option<ToolResult> {
    if *rx.borrow() { return None; }
    let id = sanitize_and_redact(&job.action.target.id);
    {
        let mut progress = progress_lock(progress);
        progress.current.insert(index, id.clone());
        progress.emit(FleetEvent {
            tool: Some(id.clone()), idx: Some(index + 1), total: Some(options.total),
            ..FleetEvent::new("tool_start")
        });
    }
    let start = Instant::now();
    let mut row = tokio::select! {
        biased;
        _ = stopped(&mut rx) => make_row(job, "cancelled", "Interrupted."),
        row = perform(ctx, job, progress, system, options) => row,
    };
    row.duration = start.elapsed().as_secs();
    {
        let mut progress = progress_lock(progress);
        progress.current.remove(&index);
        progress.emit(FleetEvent {
            tool: Some(id), result: Some(row.result.clone()), note: Some(row.note.clone()),
            warning: row.warning.then_some(true),
            idx: Some(index + 1), total: Some(options.total),
            ..FleetEvent::new("tool_done")
        });
    }
    Some(row)
}

fn make_row(job: &PlannedJob, result: &str, note: &str) -> ToolResult {
    let before = job.installed.as_ref().map(|installed| installed.version.as_str())
        .unwrap_or(if job.action.target.is_system { "" } else { "not installed" });
    let before = sanitize_and_redact(before);
    ToolResult {
        tool: sanitize_and_redact(&job.action.target.id), channel: sanitize_and_redact(&job.action.target.channel),
        result: result.to_owned(), after: before.clone(), before, note: sanitize_and_redact(note),
        system_covered: job.action.system_covered,
        ..ToolResult::default()
    }
}

async fn perform(
    ctx: &EngineContext,
    job: &PlannedJob,
    progress: &Arc<Mutex<Progress>>,
    system: &BTreeMap<String, String>,
    options: RunOptionsShared,
) -> ToolResult {
    let action = &job.action;
    if !action.result.is_empty() && action.steps.is_empty() {
        let result = if action.result == "current" { "unchanged" } else { action.result.as_str() };
        return make_row(job, result, &action.note);
    }
    if ctx.provider_ctx.dry_run {
        return make_row(job, if action.steps.is_empty() && !action.system_covered { "unchanged" } else { "planned" }, &action.note);
    }
    let Some(provider) = ctx.registry.get(&action.target.channel) else {
        return make_row(job, "failed", "The update provider is unavailable.");
    };
    if job.system_manager.is_some() {
        return after_system(ctx, job, provider.as_ref(), progress).await;
    }
    if action.target.channel == "pacman" && transport(&action.target) && action.kind == "update"
        && !matches!(system.get("pacman").map(String::as_str), Some("completed" | "unchanged"))
    {
        ctx.provider_ctx.invalidate_provider("pacman").await;
        let safe = provider.outdated(&ctx.provider_ctx).await.is_ok_and(|updates| {
            updates.into_keys().all(|name| transport(&Target { spec: name, ..Target::default() }))
        });
        if !safe {
            return make_row(job, "deferred", "Finish the Arch system upgrade before updating Tailscale.");
        }
    }
    let bulk_before = if action.target.is_bulk { bulk_snapshot(ctx, provider.as_ref(), action).await } else { None };
    let mut row = make_row(job, "", &action.note);
    let mut warning = false;
    let mut performed = false;
    let mut settled = None;
    let mut failure = None;
    for step in &action.steps {
        performed = true;
        match run_step(ctx, &action.target, step, progress, options).await {
            Ok(outcome) => {
                warning |= outcome.warning;
                if outcome.settled.is_some() {
                    settled = outcome.settled;
                    break;
                }
            }
            Err((status, note)) => {
                failure = Some((status, note));
                break;
            }
        }
    }
    ctx.provider_ctx.invalidate_provider(&action.target.channel).await;
    if action.target.channel == "pacman" {
        ctx.provider_ctx.invalidate_provider("aur").await;
    }
    if let Some((status, note)) = settled {
        let mut row = make_row(job, status, note);
        row.warning = warning;
        return row;
    }
    if !action.target.is_bulk {
        if let Some((status, note)) = failure.as_ref() {
            let mut row = make_row(job, status, note);
            row.warning = warning;
            return row;
        }
    }
    row.warning = warning;
    if action.target.is_system {
        if action.target.channel == "apt" && action.note == SCOPED_APT_NOTE {
            return finish_scoped_apt(ctx, job, provider.as_ref(), progress, options).await;
        }
        row.result = if performed { "completed" } else { "unchanged" }.into();
        return row;
    }
    let installed = provider.installed(&ctx.provider_ctx, &action.target).await;
    if action.target.is_bulk {
        let bulk_after = bulk_snapshot(ctx, provider.as_ref(), action).await;
        let label = job.installed.as_ref();
        if let (Some(before), Some(after)) = (bulk_before, bulk_after) {
            let summary = summarize_bulk(&action.target.channel, before, after, label);
            row.result = remap_result("completed", &row.channel, &row.before, &row.after, Some(&summary));
            row.note = format!("{} updated, {} unchanged, {} failed.", summary.updated, summary.unchanged, summary.failed);
            row.bulk = Some(summary);
        } else {
            row.result = "unverified".into();
            row.note = "Could not compare the installed items before and after the update.".into();
        }
        if let Some((status, note)) = failure {
            row.result = status.into();
            row.warning = warning || row.bulk.as_ref().is_some_and(|bulk| bulk.updated > 0);
            if !row.note.is_empty() { row.note.push(' '); }
            row.note.push_str(&sanitize_and_redact(&note));
        }
        if let Ok(Some(after)) = installed { row.after = sanitize_and_redact(&after.version); }
        return row;
    }
    match installed {
        Ok(Some(after)) => {
            row.after = sanitize_and_redact(&after.version);
            row.result = if action.kind == "remove" {
                row.warning = true;
                row.note = "The tool is still installed.".into();
                "unverified".into()
            } else {
                let settled = if action.result == "self-updated" { "self-updated" } else { "completed" };
                remap_result(settled, &row.channel, &row.before, &row.after, None)
            };
            if let Some(latest) = &job.latest {
                if row.result == "unchanged" && channel_vercmp(&row.channel, &latest.version, &after.version) == Ordering::Greater {
                    row.result = "unverified".into();
                    row.note = "The installed version did not reach the available version.".into();
                    row.warning = true;
                }
            }
        }
        Ok(None) => {
            row.after = "not installed".into();
            row.result = if action.kind == "remove" { "removed" } else { "unverified" }.into();
            if action.kind != "remove" { row.note = "Could not confirm installation after the updater ran.".into(); }
        }
        Err(error) => {
            row.after = "unknown".into();
            row.result = "unverified".into();
            row.note = sanitize_and_redact(&error.to_string());
            row.warning = true;
        }
    }
    row.warning |= row.result == "downgraded";
    row
}

async fn after_system(
    ctx: &EngineContext, job: &PlannedJob, provider: &dyn Provider, progress: &Arc<Mutex<Progress>>,
) -> ToolResult {
    let target = &job.action.target;
    let spec = target.spec.split_whitespace().next().unwrap_or(&target.spec);
    if target.channel == "winget" {
        let outcome = progress_lock(progress).winget_results.get(&spec.to_ascii_lowercase()).copied();
        if let Some(outcome) = outcome {
            let note = format!("Winget reported {} (0x{:08X}).", outcome.result, outcome.code);
            let mut row = make_row(job, outcome.result, &note);
            match provider.installed(&ctx.provider_ctx, target).await {
                Ok(Some(after)) => row.after = sanitize_and_redact(&after.version),
                _ if outcome.result == "updated" => row.after = "unknown".into(),
                _ => {}
            }
            return row;
        }
    }
    // The system job invalidates these reads before this stage even if its upgrade failed.
    let outdated = provider.outdated(&ctx.provider_ctx).await;
    let installed = provider.installed(&ctx.provider_ctx, target).await;
    let Ok(Some(after)) = installed else {
        return make_row(job, "unverified", "Could not verify the installed version after the system upgrade.");
    };
    let mut row = make_row(job, "deferred", "The system upgrade did not confirm this tool is current.");
    row.after = sanitize_and_redact(&after.version);
    let newer = |latest: &str| channel_vercmp(&target.channel, latest, &after.version) == Ordering::Greater;
    let basename = spec.rsplit(['/', ':']).next().unwrap_or(spec);
    if !after.version.is_empty() && after.version != "unknown" {
        match outdated {
            Ok(updates) => {
                let pending = updates.iter().find(|(name, _)| [spec, basename, target.id.as_str()].iter()
                    .any(|candidate| name.eq_ignore_ascii_case(candidate))).map(|(_, version)| version);
                if !pending.is_some_and(|version| version.is_empty() || newer(version)) {
                    row.result = remap_result("completed", &target.channel, &row.before, &row.after, None);
                    row.note = format!("Covered by system:{}.", target.channel);
                }
            }
            Err(_) => {
                if let Ok(Some(latest)) = provider.latest(&ctx.provider_ctx, target).await {
                    if !latest.version.is_empty() && !newer(&latest.version) {
                        row.result = remap_result("completed", &target.channel, &row.before, &row.after, None);
                        row.note = format!("Covered by system:{}.", target.channel);
                    }
                }
            }
        }
    }
    row
}

async fn bulk_snapshot(ctx: &EngineContext, provider: &dyn Provider, action: &Action) -> Option<HashMap<String, String>> {
    let records = provider.extras(&ctx.provider_ctx).await.ok()?;
    if records.is_empty() && action.target.channel == "vscode-ext" {
        let mut versions = HashMap::new();
        for step in &action.steps {
            let output = run_read(&step.program, &["--list-extensions", "--show-versions"], 30, ctx.config.provider_max_bytes).await.ok()?;
            if output.exit_code != 0 || output.stdout.len() >= ctx.config.provider_max_bytes { return None; }
            for line in output.stdout.lines() {
                if let Some((name, version)) = line.trim().rsplit_once('@') {
                    if name.contains('.') && !version.is_empty() {
                        versions.insert(format!("{}:{name}", step.program), version.to_owned());
                    }
                }
            }
        }
        return Some(versions);
    }
    if records.is_empty() && action.target.channel == "rustup" {
        let mut versions = HashMap::new();
        let program = &action.steps.first()?.program;
        let output = run_read(program, &["toolchain", "list"], 30, ctx.config.provider_max_bytes).await.ok()?;
        if output.exit_code != 0 || output.stdout.len() >= ctx.config.provider_max_bytes { return None; }
        for line in output.stdout.lines() {
            if let Some(name) = line.split_whitespace().next() {
                let target = Target { id: name.into(), spec: name.into(), channel: "rustup".into(), ..Target::default() };
                if let Some(installed) = provider.installed(&ctx.provider_ctx, &target).await.ok()? {
                    versions.insert(name.to_owned(), installed.version);
                }
            }
        }
        return Some(versions);
    }
    Some(records.into_iter().filter(|record| !record.name.is_empty())
        .map(|record| (record.name, record.version)).collect())
}

fn summarize_bulk(
    channel: &str,
    before: HashMap<String, String>,
    after: HashMap<String, String>,
    installed: Option<&Installed>,
) -> BulkSummary {
    let defaults = if channel == "vscode-ext" { ("extension", "extensions") } else { ("tool", "tools") };
    let mut summary = BulkSummary {
        unit_singular: installed.and_then(|value| value.bulk_unit_singular.clone()).unwrap_or_else(|| defaults.0.into()),
        unit_plural: installed.and_then(|value| value.bulk_unit_plural.clone()).unwrap_or_else(|| defaults.1.into()),
        ..BulkSummary::default()
    };
    for (item, version) in &before {
        match after.get(item) {
            Some(new) if version == new => summary.unchanged += 1,
            Some(new) if channel_vercmp(channel, new, version) == Ordering::Greater => summary.updated += 1,
            Some(new) if channel_vercmp(channel, new, version) == Ordering::Equal => summary.unchanged += 1,
            _ => summary.failed += 1,
        }
    }
    summary.updated += after.keys().filter(|name| !before.contains_key(*name)).count() as u32;
    summary
}

async fn finish_scoped_apt(
    ctx: &EngineContext,
    job: &PlannedJob,
    provider: &dyn Provider,
    progress: &Arc<Mutex<Progress>>,
    options: RunOptionsShared,
) -> ToolResult {
    let outdated = match provider.outdated(&ctx.provider_ctx).await {
        Ok(outdated) => outdated,
        Err(err) => return make_row(job, "failed", &err.to_string()),
    };
    let mut names: Vec<_> = outdated.into_keys().collect();
    names.sort_unstable();
    let mut row = make_row(job, "unchanged", &job.action.note);
    for name in names {
        let id = format!("pkg:apt:{name}");
        if package_id(&id).is_none() { continue; }
        let target = Target { id, spec: name, channel: "apt".into(), ..Target::default() };
        if transport(&target) || ctx.prefs.policy_reason(&target.id).is_some() { continue; }
        let action = match provider.update(&ctx.provider_ctx, &target).await {
            Ok(action) if action.result.is_empty() && !action.steps.is_empty() => action,
            Ok(action) => return make_row(job, "deferred", &action.note),
            Err(err) => return make_row(job, "failed", &err.to_string()),
        };
        for step in &action.steps {
            match run_step(ctx, &job.action.target, step, progress, options).await {
                Ok(outcome) => row.warning |= outcome.warning,
                Err((status, note)) => return make_row(job, status, &note),
            }
        }
        row.result = "completed".into();
    }
    ctx.provider_ctx.invalidate_provider("apt").await;
    row
}

const WINGET_REBOOT_REASON: &str = "Winget updates installed; restart required.";

#[derive(Clone, Copy)]
struct WingetResult {
    result: &'static str,
    code: u32,
}

fn parse_winget_result(line: &str) -> Option<(&str, WingetResult)> {
    let (id, fields) = line.trim().strip_prefix("winget result: ")?.split_once('|')?;
    let id = id.trim();
    if !super::prefs::valid_package(id) {
        return None;
    }
    let (result, hex) = fields.split_once('|')?;
    let result = match result.trim() {
        "updated" => "updated",
        "unchanged" => "unchanged",
        "skipped" => "skipped",
        "deferred" => "deferred",
        "failed" => "failed",
        _ => return None,
    };
    let code = u32::from_str_radix(hex.trim().strip_prefix("0x")?, 16).ok()?;
    Some((id, WingetResult { result, code }))
}

fn winget_needs_restart(code: u32) -> bool {
    matches!(code, 0x8A150109 | 0x8A15010B)
}

#[derive(Default)]
struct StepOutcome {
    warning: bool,
    settled: Option<(&'static str, &'static str)>,
}

fn known_exit(target: &Target, program: &str, exit_code: i32) -> Option<(&'static str, &'static str, bool)> {
    if target.channel == "windows-update" || target.id == "system:windows-update" {
        return match exit_code {
            10 => Some(("unchanged", "No Windows software updates are waiting.", false)),
            11 => Some(("skipped", "Updates skipped: user input or license agreement required.", false)),
            12 => Some(("deferred", "Restart required before installing Windows updates.", true)),
            3010 => Some(("completed", "Windows updates installed; restart required.", true)),
            3011 => Some(("failed", "Some Windows updates failed; restart required.", true)),
            _ => None,
        };
    }
    let executable = program.rsplit(['/', '\\']).next().unwrap_or(program);
    if exit_code == 2 && (target.channel == "fwupd" || executable == "fwupdmgr") {
        return Some(("unchanged", "No firmware updates are waiting.", false));
    }
    if target.channel == "winget" && target.id != "system:winget" && !target.is_system {
        // ExitStatus::code() is i32, including for Windows HRESULTs with the high bit set.
        return match exit_code as u32 {
            0x8A15002B | 0x8A15004F => Some(("unchanged", "No applicable Winget update was found.", false)),
            0x8A150050 | 0x8A150068 | 0x8A15008E => Some(("skipped", "Winget skipped this package.", false)),
            0x8A15010A => Some(("deferred", "Close the app before updating it with Winget.", false)),
            code if winget_needs_restart(code) => Some(("completed", WINGET_REBOOT_REASON, true)),
            _ => None,
        };
    }
    None
}

async fn run_step(
    ctx: &EngineContext, target: &Target, step: &Step, progress: &Arc<Mutex<Progress>>, run: RunOptionsShared,
) -> std::result::Result<StepOutcome, (&'static str, String)> {
    let tool = target.id.as_str();
    let no_sudo = ctx.provider_ctx.no_sudo || ctx.prefs.sudo == "never";
    let uses_sudo = matches!(step.privilege, Privilege::Sudo | Privilege::HelperSudo);
    let prompt = uses_sudo && run.interactive && ctx.prefs.sudo == "prompt" && !no_sudo;
    let attached = run.interactive && (step.needs_tty || prompt);
    if step.needs_tty && !attached {
        return Err(("deferred", "This update needs an interactive terminal.".into()));
    }
    if (uses_sudo && no_sudo && !platform::is_root())
        || (step.privilege == Privilege::Elevated && !platform::is_elevated())
    {
        let note = "Administrator access is required for this update.";
        progress_lock(progress).emit(FleetEvent {
            tool: Some(tool.into()), reason: Some(note.into()), ..FleetEvent::new("sudo_needed")
        });
        return Err(("deferred", note.into()));
    }

    let mut program = step.program.as_str();
    let mut args = step.args.clone();
    if step.privilege == Privilege::Sudo && !platform::is_root() {
        program = "sudo";
        let mut elevated = Vec::new();
        if !prompt { elevated.push("-n".to_owned()); }
        // Keep the manager as the sudo command so per-command sudoers rules apply.
        elevated.push("--".into());
        elevated.push(step.program.clone());
        elevated.extend(args);
        args = elevated;
    }
    if prompt {
        let _ = writeln!(io::stderr().lock(), "Administrator access may be required for {tool}.");
    }
    let detach_tty = !attached && !(run.authenticated && uses_sudo);
    let opts = RunOptions {
        cwd: step.cwd.clone(),
        env: step.env.iter().map(|(key, value)| (key.clone(), value.clone())).collect(),
        timeout_secs: step.timeout_secs.filter(|&secs| secs > 0).unwrap_or(ctx.config.run_provider_timeout.max(1)),
        idle_timeout_secs: step.idle_timeout_secs,
        max_bytes: ctx.config.provider_max_bytes,
        interactive: attached, detach_tty,
        detect_prompts: !attached,
    };
    let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let limit = ctx.config.provider_max_bytes;
    let sink = Arc::clone(progress);
    let callback_tool = tool.to_owned();
    let output = run_command(program, &args, &opts, Some(Arc::new(move |line, stderr| {
        use std::sync::atomic::Ordering::Relaxed;
        let prior = seen.fetch_add(line.len().saturating_add(1), Relaxed);
        if prior < limit {
            progress_lock(&sink).log_line(&callback_tool, truncate_utf8_bytes(line, limit - prior), stderr);
        }
    }))).await.map_err(|err| ("failed", err.to_string()))?;
    if tool == "system:winget" {
        let mut progress = progress_lock(progress);
        // Combined output can interleave stderr with stdout in the middle of a line.
        for (id, result) in output.combined.lines().chain(output.stdout.lines()).filter_map(parse_winget_result) {
            if winget_needs_restart(result.code) {
                progress.reboot_reasons.insert(WINGET_REBOOT_REASON);
            }
            progress.winget_results.insert(id.to_ascii_lowercase(), result);
        }
    }
    let lower = output.combined.to_ascii_lowercase();
    let needs_sudo = lower.contains("sudo: a password is required") || lower.contains("sudo: a terminal is required")
        || lower.contains("sudo: no tty") || lower.contains("sudo: no askpass");
    if needs_sudo || (uses_sudo && output.prompt_detected.is_some()) {
        let note = "Administrator authentication is required. Run aiup from a terminal or configure non-interactive sudo.";
        progress_lock(progress).emit(FleetEvent {
            tool: Some(tool.into()), reason: Some(note.into()), ..FleetEvent::new("sudo_needed")
        });
        return Err(("deferred", note.into()));
    }
    if output.timed_out || output.idle_timed_out {
        return Err(("failed", format!("{} timed out.", step.description)));
    }
    if output.prompt_detected.is_some() {
        return Err(("deferred", "The updater needs interactive input.".into()));
    }
    if let Some((result, note, reboot_needed)) = known_exit(target, &step.program, output.exit_code) {
        if reboot_needed {
            progress_lock(progress).reboot_reasons.insert(note);
        }
        return Ok(StepOutcome { warning: has_real_warning(&output.combined), settled: Some((result, note)) });
    }
    if output.exit_code != 0 {
        let detail = output.combined.lines().rev().find(|line| !line.trim().is_empty())
            .map(|line| truncate_utf8_bytes(line.trim(), 300)).unwrap_or("");
        return Err(("failed", format!("{} exited with status {}. {detail}", step.description, output.exit_code)));
    }
    Ok(StepOutcome { warning: has_real_warning(&output.combined), ..StepOutcome::default() })
}

async fn reboot_status(ctx: &EngineContext, jobs: &[PlannedJob]) -> Option<RebootStatus> {
    let mut reboot = RebootStatus::default();
    let mut reasons = Vec::new();
    for job in jobs.iter().filter(|job| job.action.target.is_system) {
        let Some(provider) = ctx.registry.get(&job.action.target.channel) else { continue };
        if let Ok(Some(status)) = provider.reboot_status(&ctx.provider_ctx).await {
            reboot.needed |= status.needed;
            reboot.services.extend(status.services.into_iter().map(|name| sanitize_and_redact(&name)));
            if !status.reason.is_empty() && (status.needed || !reboot.services.is_empty()) {
                reasons.push(sanitize_and_redact(&status.reason));
            }
        }
    }
    reboot.services.sort_unstable();
    reboot.services.dedup();
    reasons.sort_unstable();
    reasons.dedup();
    reboot.reason = reasons.join(" ");
    (reboot.needed || !reboot.services.is_empty()).then_some(reboot)
}
