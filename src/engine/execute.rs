//! Stage scheduling, process execution, and fleet event spooling.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{OnceCell, Semaphore, watch};
use tokio::task::{JoinHandle, JoinSet};

use crate::error::{AiupError, EXIT_FAILED, EXIT_INTERRUPTED, Result};
use crate::fleet::{EventSink, FleetEvent};
use crate::model::{
    Action, BulkSummary, ExecutionLane, Installed, PlatformKind, Privilege, RebootStatus, Step,
    SystemUpdateSummary, Target, ToolResult,
};
use crate::platform::{self, SudoKeepalive, proc::{RunOptions, run_command, run_read}};
use crate::providers::{Provider, agent_browser_chrome, cua_driver};
use crate::redact::{sanitize_and_redact, truncate_utf8_bytes};
use crate::timeutil::new_uuid_v4;
use crate::versions::{channel_vercmp, version_is_greater};

use super::history::RunLog;
use super::plan::{
    PlannedJob, SCOPED_APT_NOTE, SYSTEM_ORDER, build_plan, package_id, target_policy_reason,
    transport, user_lane_key,
};
use super::report::{RUN_SCHEMA, has_real_warning, remap_result, tally};
use super::{EngineContext, RunReport, RunRequest};

type OutdatedCache = Arc<tokio::sync::Mutex<HashMap<String, Arc<OnceCell<Arc<Option<HashMap<String, String>>>>>>>>;

const WIN_TS_MAX_WAIT_SECS: u64 = 30;
const WIN_TS_NO_TARGET_WAIT_SECS: u64 = 10;
const WIN_TS_BACKOFF_SECS: &[u64] = &[1, 2, 3, 4, 5, 5, 5, 5];

struct Progress {
    events: Option<EventSink>,
    log: Option<RunLog>,
    error: Option<AiupError>,
    current: BTreeMap<usize, String>,
    reboot_reasons: BTreeSet<&'static str>,
    winget_results: HashMap<String, WingetResult>,
    verbose: bool,
    any_step_ran: bool,
    updated_channels: BTreeSet<String>,
}

impl Progress {
    fn emit(&mut self, event: FleetEvent) {
        if let Some(events) = &mut self.events {
            if let Err(err) = events.emit(event) {
                self.error.get_or_insert(err);
            }
        }
    }

    fn log_clean_line(&mut self, tool: &str, line: String, is_stderr: bool) {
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

fn log_progress_line(progress: &Mutex<Progress>, tool: &str, line: &str, is_stderr: bool) {
    let clean = sanitize_and_redact(line);
    progress_lock(progress).log_clean_line(tool, clean, is_stderr);
}

fn apply_record_error(report: &mut RunReport, error: AiupError) {
    if !report.interrupted {
        report.exit_code = EXIT_FAILED;
    }
    let note = sanitize_and_redact(&error.to_string());
    if !report.note.is_empty() {
        report.note.push(' ');
    }
    report.note.push_str(&format!("Could not finish writing run records. {note}"));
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
    let has_events = events.is_some();
    let ctx = Arc::new(ctx.clone());
    let progress = Arc::new(Mutex::new(Progress {
        events, log: None, error: None, current: BTreeMap::new(),
        reboot_reasons: BTreeSet::new(), winget_results: HashMap::new(),
        verbose: req.verbose && !req.json,
        any_step_ran: false,
        updated_channels: BTreeSet::new(),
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
    let heartbeat = has_events.then(|| {
        let heartbeat_progress = Arc::clone(&progress);
        let heartbeat_seconds = ctx.config.heartbeat_seconds.max(1);
        AbortOnDrop(tokio::spawn(async move {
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
        }))
    });

    let result = schedule(&ctx, req, jobs, &progress, &mut rx).await;
    drop(heartbeat);
    let any_step_ran = progress_lock(&progress).any_step_ran;
    // A normal schedule invalidates before rebuilding the inventory. Only
    // invalidate here when an early error bypassed that point.
    if result.is_err() && !ctx.provider_ctx.dry_run && any_step_ran {
        crate::detect::invalidate_cache(&ctx.paths);
    }
    let mut progress = progress_lock(&progress);
    match result {
        Ok(mut report) => {
            report.duration = start.elapsed().as_secs();
            if let Some(error) = progress.error.take() {
                apply_record_error(&mut report, error);
            }
            if let Some(log) = &mut progress.log {
                report.log = Some(log.path.display().to_string());
                if let Err(err) = log.finish(&ctx, &report) {
                    apply_record_error(&mut report, err);
                }
            }
            if let Some(reboot) = &report.reboot {
                if reboot.needed {
                    progress.emit(FleetEvent {
                        reason: Some(reboot.reason.clone()), ..FleetEvent::new("reboot_needed")
                    });
                }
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
    let involves_brew_cask = jobs.iter().any(|job| {
        job.action.target.channel == "brew-cask"
            && (!job.action.steps.is_empty()
                || job.action.system_covered
                || !ctx.paths.observed_bundles_file().is_file())
    });
    #[cfg(target_os = "macos")]
    if !*rx.borrow() && !ctx.provider_ctx.dry_run && involves_brew_cask {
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

    let run = RunOptionsShared { interactive, authenticated, total: jobs.len() };
    let mut rows: Vec<Option<ToolResult>> = vec![None; jobs.len()];
    let mut system = BTreeMap::new();
    let outdated_cache: OutdatedCache = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
    let mut prefetched = false;
    let mut stages = Vec::<(usize, &PlannedJob)>::new();
    let mut last_stage = "";
    for (index, job) in jobs.iter().enumerate() {
        let stage = phase(&job.action.lane);
        if stage != last_stage && !stages.is_empty() {
            execute_stage_group(
                ctx, &jobs, &stages, progress, &mut rows, &mut system, &outdated_cache,
                rx, run, &mut prefetched,
            ).await?;
            stages.clear();
        }
        last_stage = stage;
        stages.push((index, job));
    }
    if !stages.is_empty() {
        execute_stage_group(
            ctx, &jobs, &stages, progress, &mut rows, &mut system, &outdated_cache,
            rx, run, &mut prefetched,
        ).await?;
    }
    if let Some(keepalive) = keepalive { keepalive.stop().await; }

    let any_step_ran = progress_lock(progress).any_step_ran;
    if !ctx.provider_ctx.dry_run && any_step_ran {
        crate::detect::invalidate_cache(&ctx.paths);
    }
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
            pending = pending_unrun_system_updates(ctx, &system) => { report.system_updates = pending; }
        }
    }
    if !*rx.borrow() && !ctx.provider_ctx.dry_run && any_step_ran && matches!(report.mode.as_str(), "update" | "full" | "core") {
        let updated_channels = progress_lock(progress).updated_channels.clone();
        tokio::select! {
            biased;
            _ = stopped(rx) => {}
            result = super::cleanup::run_cache_cleanup(ctx, &updated_channels) => match result {
                Ok(bytes) => report.freed_bytes = bytes,
                Err(err) => report.note = format!("Cache cleanup stopped. {}", sanitize_and_redact(&err.to_string())),
            }
        }
    }
    if !*rx.borrow() && !ctx.provider_ctx.dry_run && req.tools.is_empty()
        && matches!(report.mode.as_str(), "update" | "full" | "core")
        && (any_step_ran || req.json || !ctx.paths.inventory_seen_file().is_file())
    {
        tokio::select! {
            biased;
            _ = stopped(rx) => {}
            result = super::coverage_diff_with_incomplete(ctx, true) => match result {
                Ok((diff, incomplete_providers)) => {
                    report.since_last_run = Some(diff);
                    if !incomplete_providers.is_empty() {
                        if !report.note.is_empty() { report.note.push(' '); }
                        report.note.push_str(&format!(
                            "Preserved saved coverage inventory because {} could not be read.",
                            sanitize_and_redact(&incomplete_providers.join(", "))
                        ));
                    }
                }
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

async fn pending_unrun_system_updates(
    ctx: &EngineContext,
    system: &BTreeMap<String, String>,
) -> Vec<SystemUpdateSummary> {
    let managers: Vec<&'static str> = if !ctx.provider_ctx.dry_run && ctx.prefs.system == "auto" {
        if ctx.prefs.mas == "report" && !system.contains_key("mas") {
            vec!["mas"]
        } else {
            return Vec::new();
        }
    } else {
        SYSTEM_ORDER
            .iter()
            .copied()
            .filter(|&manager| {
                !(manager == "mas" && ctx.prefs.mas == "off")
                    && !matches!(system.get(manager).map(String::as_str), Some("failed" | "unverified"))
                    && (ctx.provider_ctx.dry_run || !system.contains_key(manager))
            })
            .collect()
    };
    if managers.is_empty() {
        return Vec::new();
    }
    let permits = Arc::new(Semaphore::new(ctx.config.check_workers.max(1)));
    let mut tasks = JoinSet::new();
    for (index, manager) in managers.into_iter().enumerate() {
        let Some(provider) = ctx.registry.get(manager) else { continue };
        let provider_ctx = ctx.provider_ctx.clone();
        let permits = Arc::clone(&permits);
        tasks.spawn(async move {
            let _permit = permits.acquire().await.ok()?;
            if !super::channels::provider_available(&provider_ctx, provider.as_ref()).await {
                return None;
            }
            let summary = match provider.outdated(&provider_ctx).await {
                Ok(updates) if updates.is_empty() => return None,
                Ok(updates) => {
                    let mut items: Vec<_> = updates
                        .into_keys()
                        .map(|item| sanitize_and_redact(&item))
                        .collect();
                    items.sort_unstable();
                    SystemUpdateSummary {
                        manager: manager.into(),
                        count: items.len() as u32,
                        items,
                        note: String::new(),
                    }
                }
                Err(err) => SystemUpdateSummary {
                    manager: manager.into(),
                    note: sanitize_and_redact(&err.to_string()),
                    ..SystemUpdateSummary::default()
                },
            };
            Some((index, summary))
        });
    }
    let mut rows = Vec::new();
    while let Some(task) = tasks.join_next().await {
        if let Ok(Some(row)) = task {
            rows.push(row);
        }
    }
    rows.sort_by_key(|(index, _)| *index);
    rows.into_iter().map(|(_, summary)| summary).collect()
}

fn collect_prefetch_groups(jobs: &[PlannedJob]) -> BTreeMap<String, BTreeMap<String, Vec<Target>>> {
    let mut by_lane = BTreeMap::<String, BTreeMap<String, Vec<Target>>>::new();
    for job in jobs.iter().filter(|job| {
        !job.action.steps.is_empty()
            && !job.action.target.is_system
            && job.action.kind != "remove"
            && job.action.target.id != "brew"
            && matches!(job.action.target.channel.as_str(), "brew" | "brew-cask")
    }) {
        let lane_key = user_lane_key(&job.action.target.channel).to_owned();
        by_lane
            .entry(lane_key)
            .or_default()
            .entry(job.action.target.channel.clone())
            .or_default()
            .push(job.action.target.clone());
    }
    by_lane
}

async fn maybe_prefetch(
    ctx: &EngineContext,
    jobs: &[PlannedJob],
    progress: &Arc<Mutex<Progress>>,
    rx: &mut watch::Receiver<bool>,
    prefetched: &mut bool,
) {
    if *prefetched || !ctx.config.brew_prefetch || ctx.provider_ctx.dry_run || *rx.borrow() {
        return;
    }
    *prefetched = true;
    let groups = collect_prefetch_groups(jobs);
    if groups.is_empty() {
        return;
    }
    progress_lock(progress).emit(FleetEvent {
        phase: Some("prefetch".into()),
        ..FleetEvent::new("phase")
    });
    tokio::select! {
        biased;
        _ = stopped(rx) => {}
        () = run_prefetch_groups(ctx, groups) => {}
    }
}

async fn run_prefetch_groups(
    ctx: &EngineContext,
    by_lane: BTreeMap<String, BTreeMap<String, Vec<Target>>>,
) {
    let mut tasks = JoinSet::new();
    let permits = Arc::new(Semaphore::new(ctx.config.check_workers.max(1)));
    for channels in by_lane.into_values() {
        let mut steps = Vec::new();
        for (channel, targets) in channels {
            if let Some(provider) = ctx.registry.get(&channel) {
                steps.push((provider, targets));
            }
        }
        if steps.is_empty() {
            continue;
        }
        let provider_ctx = ctx.provider_ctx.clone();
        let permits = Arc::clone(&permits);
        tasks.spawn(async move {
            if let Ok(_permit) = permits.acquire().await {
                // Serialize providers that share a lane (for example brew and brew-cask).
                for (provider, targets) in steps {
                    let _ = provider.prefetch(&provider_ctx, &targets).await;
                }
            }
        });
    }
    while tasks.join_next().await.is_some() {}
}

#[allow(clippy::too_many_arguments)]
async fn execute_stage_group(
    ctx: &Arc<EngineContext>,
    all_jobs: &[PlannedJob],
    stages: &[(usize, &PlannedJob)],
    progress: &Arc<Mutex<Progress>>,
    rows: &mut [Option<ToolResult>],
    system: &mut BTreeMap<String, String>,
    outdated_cache: &OutdatedCache,
    rx: &mut watch::Receiver<bool>,
    options: RunOptionsShared,
    prefetched: &mut bool,
) -> Result<()> {
    let stage = phase(&stages[0].1.action.lane);
    if stage == "infra" {
        let split = stages
            .iter()
            .take_while(|(_, job)| job.action.target.id == "brew")
            .count();
        if split > 0 {
            execute_stage(
                ctx, &stages[..split], progress, rows, system, outdated_cache, rx, options, true,
            ).await?;
            if split < stages.len() {
                if stages[split..].iter().any(|(_, job)| {
                    !job.action.steps.is_empty()
                        && job.action.kind != "remove"
                        && matches!(job.action.target.channel.as_str(), "brew" | "brew-cask")
                }) {
                    maybe_prefetch(ctx, all_jobs, progress, rx, prefetched).await;
                }
                execute_stage(
                    ctx, &stages[split..], progress, rows, system, outdated_cache, rx, options, false,
                ).await?;
            }
            return Ok(());
        }
        if stages.iter().any(|(_, job)| {
            !job.action.steps.is_empty()
                && job.action.kind != "remove"
                && matches!(job.action.target.channel.as_str(), "brew" | "brew-cask")
        }) {
            maybe_prefetch(ctx, all_jobs, progress, rx, prefetched).await;
        }
    } else if matches!(stage, "user" | "transport-last") {
        maybe_prefetch(ctx, all_jobs, progress, rx, prefetched).await;
    }
    execute_stage(ctx, stages, progress, rows, system, outdated_cache, rx, options, true).await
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

#[allow(clippy::too_many_arguments)]
async fn execute_stage(
    ctx: &Arc<EngineContext>,
    jobs: &[(usize, &PlannedJob)],
    progress: &Arc<Mutex<Progress>>,
    rows: &mut [Option<ToolResult>],
    system: &mut BTreeMap<String, String>,
    outdated_cache: &OutdatedCache,
    rx: &watch::Receiver<bool>,
    options: RunOptionsShared,
    emit_phase: bool,
) -> Result<()> {
    let stage = phase(&jobs[0].1.action.lane);
    if *rx.borrow() { return Ok(()); }
    if emit_phase {
        progress_lock(progress).emit(FleetEvent { phase: Some(stage.into()), ..FleetEvent::new("phase") });
    }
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
    // TTY and prompt-mode sudo jobs run serially before launching background lanes.
    for (index, job) in terminal {
        let row = run_one(ctx, job, index, progress, system, outdated_cache, rx.clone(), options).await;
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
        let (ctx, progress, statuses, outdated_cache, rx) = (
            Arc::clone(ctx),
            Arc::clone(progress),
            Arc::clone(&statuses),
            Arc::clone(outdated_cache),
            rx.clone(),
        );
        groups.spawn(async move {
            let mut results = Vec::new();
            for (index, job) in lane {
                if let Some(row) = run_one(&ctx, &job, index, &progress, &statuses, &outdated_cache, rx.clone(), options).await {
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

#[allow(clippy::too_many_arguments)]
async fn run_one(
    ctx: &EngineContext,
    job: &PlannedJob,
    index: usize,
    progress: &Arc<Mutex<Progress>>,
    system: &BTreeMap<String, String>,
    outdated_cache: &OutdatedCache,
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
    let mut cancel_rx = rx.clone();
    let mut row = tokio::select! {
        biased;
        _ = stopped(&mut rx) => make_row(job, "cancelled", "Interrupted."),
        row = perform(ctx, job, progress, system, outdated_cache, &mut cancel_rx, options) => row,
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

fn version_known(version: &str) -> bool {
    let trimmed = version.trim();
    !trimmed.is_empty() && !matches!(trimmed, "unknown" | "not installed" | "unverified")
}

fn ver_cmp(channel: &str, left: &str, right: &str) -> Ordering {
    if channel == "brew-cask" {
        if version_is_greater(left, right) {
            Ordering::Greater
        } else if version_is_greater(right, left) {
            Ordering::Less
        } else {
            Ordering::Equal
        }
    } else {
        channel_vercmp(channel, left, right)
    }
}

fn is_windows_tailscale_verify(ctx: &EngineContext, action: &Action, performed: bool) -> bool {
    ctx.provider_ctx.platform == PlatformKind::Windows
        && transport(&action.target)
        && action.kind != "remove"
        && performed
}

fn describe_installed_read(read: &Result<Option<Installed>>) -> String {
    match read {
        Ok(Some(installed)) if version_known(&installed.version) => installed.version.clone(),
        Ok(Some(_)) => "unknown".into(),
        Ok(None) => "not installed".into(),
        Err(err) => format!("error: {err}"),
    }
}

fn windows_tailscale_read_settled(
    action: &Action,
    before_known: Option<&str>,
    target_latest: Option<&str>,
    read: &Result<Option<Installed>>,
) -> bool {
    let Ok(Some(after)) = read else {
        return false;
    };
    if !version_known(&after.version) {
        return false;
    }
    let channel = action.target.channel.as_str();
    if action.kind == "install" {
        return target_latest
            .is_none_or(|latest| ver_cmp(channel, &after.version, latest) != Ordering::Less);
    }
    if let Some(latest) = target_latest {
        ver_cmp(channel, &after.version, latest) != Ordering::Less
    } else if let Some(before) = before_known {
        ver_cmp(channel, &after.version, before) == Ordering::Greater
    } else {
        true
    }
}

async fn verify_windows_tailscale(
    ctx: &EngineContext,
    job: &PlannedJob,
    provider: &dyn Provider,
    progress: &Arc<Mutex<Progress>>,
    rx: &mut watch::Receiver<bool>,
) -> Option<(Result<Option<Installed>>, usize)> {
    let action = &job.action;
    let before_known = job
        .installed
        .as_ref()
        .map(|installed| installed.version.as_str())
        .filter(|version| version_known(version));
    let target_latest = job
        .latest
        .as_ref()
        .map(|latest| latest.version.as_str())
        .filter(|version| version_known(version));
    let before_log = before_known.unwrap_or(if action.kind == "install" { "not installed" } else { "unknown" });
    let latest_log = target_latest.unwrap_or("unknown");

    let start = Instant::now();
    let mut attempts = 1usize;
    let mut last = tokio::select! {
        biased;
        _ = stopped(rx) => return None,
        res = provider.installed(&ctx.provider_ctx, &action.target) => res,
    };
    log_progress_line(
        progress,
        &action.target.id,
        &format!(
            "Windows Tailscale verification attempt {attempts}: before={before_log} latest={latest_log} after={}",
            describe_installed_read(&last)
        ),
        false,
    );
    if windows_tailscale_read_settled(action, before_known, target_latest, &last) {
        return Some((last, attempts));
    }

    for &delay_secs in WIN_TS_BACKOFF_SECS {
        let cap = if target_latest.is_none()
            && matches!(&last, Ok(Some(installed)) if version_known(&installed.version))
        {
            Duration::from_secs(WIN_TS_NO_TARGET_WAIT_SECS)
        } else {
            Duration::from_secs(WIN_TS_MAX_WAIT_SECS)
        };
        let elapsed = start.elapsed();
        if elapsed >= cap {
            break;
        }
        let wait = Duration::from_secs(delay_secs).min(cap - elapsed);
        tokio::select! {
            biased;
            _ = stopped(rx) => return None,
            _ = tokio::time::sleep(wait) => {}
        }
        ctx.provider_ctx.invalidate_provider(&action.target.channel).await;
        attempts += 1;
        last = tokio::select! {
            biased;
            _ = stopped(rx) => return None,
            res = provider.installed(&ctx.provider_ctx, &action.target) => res,
        };
        log_progress_line(
            progress,
            &action.target.id,
            &format!(
                "Windows Tailscale verification attempt {attempts}: before={before_log} latest={latest_log} after={}",
                describe_installed_read(&last)
            ),
            false,
        );
        if windows_tailscale_read_settled(action, before_known, target_latest, &last) {
            break;
        }
    }
    Some((last, attempts))
}

#[allow(clippy::too_many_arguments)]
async fn perform(
    ctx: &EngineContext,
    job: &PlannedJob,
    progress: &Arc<Mutex<Progress>>,
    system: &BTreeMap<String, String>,
    outdated_cache: &OutdatedCache,
    rx: &mut watch::Receiver<bool>,
    options: RunOptionsShared,
) -> ToolResult {
    let action = &job.action;
    if !action.result.is_empty() && action.steps.is_empty() {
        let result = if action.result == "current" { "unchanged" } else { action.result.as_str() };
        let mut row = make_row(job, result, &action.note);
        if result == "unverified" {
            row.warning = true;
        }
        return row;
    }
    if ctx.provider_ctx.dry_run {
        return make_row(job, if action.steps.is_empty() && !action.system_covered { "unchanged" } else { "planned" }, &action.note);
    }
    let Some(provider) = ctx.registry.get(&action.target.channel) else {
        return make_row(job, "failed", "The update provider is unavailable.");
    };
    if job.system_manager.is_some() {
        return after_system(ctx, job, provider.as_ref(), progress, system, outdated_cache).await;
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
    let mut verify_note = None;
    let mut failure = None;
    let mut succeeded_steps = 0usize;
    let mut partial_failures: Vec<String> = Vec::new();
    for step in &action.steps {
        if *rx.borrow() {
            return make_row(job, "cancelled", "Interrupted.");
        }
        performed = true;
        match run_step(ctx, &action.target, step, progress, options).await {
            Ok(outcome) => {
                succeeded_steps += 1;
                warning |= outcome.warning;
                if outcome.settled.is_some() {
                    settled = outcome.settled;
                    break;
                }
                if outcome.verify_note.is_some() {
                    verify_note = outcome.verify_note;
                    break;
                }
            }
            Err((status, note)) if step.continue_on_error => {
                let label = if step.description.trim().is_empty() {
                    step.program.as_str()
                } else {
                    step.description.trim()
                };
                let detail = if !label.is_empty() && note.starts_with(label) {
                    note
                } else if !label.is_empty() {
                    format!("{label}: {note}")
                } else {
                    note
                };
                log_progress_line(
                    progress,
                    &action.target.id,
                    &format!("Step failed ({status}), continuing: {detail}"),
                    true,
                );
                partial_failures.push(detail);
                warning = true;
            }
            Err((status, note)) => {
                failure = Some((status, note));
                break;
            }
        }
    }
    if failure.is_none() && !partial_failures.is_empty() && succeeded_steps == 0 {
        failure = Some(("failed", format_partial_failures(&partial_failures)));
    }
    if performed {
        ctx.provider_ctx.invalidate_provider(&action.target.channel).await;
        if action.target.channel == "pacman" {
            ctx.provider_ctx.invalidate_provider("aur").await;
        }
    }
    if performed && failure.is_none() && settled.is_none() && action.target.channel == agent_browser_chrome::CHANNEL {
        // agent-browser picks cached Chrome folders by name, so configs must name the new build.
        let repoint = agent_browser_chrome::repoint_configs();
        for line in &repoint.changed {
            log_progress_line(progress, &action.target.id, &format!("Updated agent-browser config {line}"), false);
        }
        if !repoint.skipped.is_empty() {
            let note = format!(
                "Chrome updated, but these agent-browser configs still name the old build: {}",
                repoint.skipped.join("; ")
            );
            let mut row = make_row(job, "unverified", &sanitize_and_redact(&note));
            row.warning = true;
            return row;
        }
    }
    let mut telemetry_error = None;
    if performed && failure.is_none() && settled.is_none() && verify_note.is_none()
        && matches!(action.kind.as_str(), "install" | "update" | "migrate")
        && (cua_driver::is_target(&action.target.id) || !action.steps.iter().any(|step| step.reports_state))
    {
        match super::telemetry::disable(ctx, &action.target).await {
            Ok(Some(message)) => log_progress_line(progress, &action.target.id, message, false),
            Ok(None) => {}
            Err(note) => telemetry_error = Some(note),
        }
    }
    if let Some((status, note)) = settled {
        let mut row = make_row(job, status, note);
        row.warning = warning;
        if !partial_failures.is_empty() {
            row.result = "updated".into();
            row.warning = true;
            let summary = format_partial_failures(&partial_failures);
            if !row.note.is_empty() {
                row.note.push(' ');
            }
            row.note.push_str(&sanitize_and_redact(&summary));
        }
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
        if !partial_failures.is_empty() {
            row.result = "updated".into();
            row.warning = true;
            let summary = format_partial_failures(&partial_failures);
            if !row.note.is_empty() {
                row.note.push(' ');
            }
            row.note.push_str(&sanitize_and_redact(&summary));
            return row;
        }
        row.result = if !performed {
            "unchanged"
        } else if action.result == "deferred" {
            // Every step ran, but the plan left part of this channel for the user.
            "deferred"
        } else {
            "completed"
        }.into();
        return row;
    }

    let win_ts_verify = !action.target.is_bulk && is_windows_tailscale_verify(ctx, action, performed);
    let (installed, verify_attempts) = if win_ts_verify {
        match verify_windows_tailscale(ctx, job, provider.as_ref(), progress, rx).await {
            Some(result) => result,
            None => return make_row(job, "cancelled", "Interrupted."),
        }
    } else {
        (provider.installed(&ctx.provider_ctx, &action.target).await, 1)
    };

    if action.target.is_bulk {
        let bulk_after = bulk_snapshot(ctx, provider.as_ref(), action).await;
        let label = job.installed.as_ref();
        if let (Some(before), Some(after)) = (bulk_before, bulk_after) {
            let (summary, had_anomalies) = summarize_bulk(&action.target.channel, before, after, label);
            row.result = remap_result("completed", &row.channel, &row.before, &row.after, Some(&summary));
            row.note = format!("{} updated, {} unchanged, {} failed.", summary.updated, summary.unchanged, summary.failed);
            row.warning |= had_anomalies;
            row.bulk = Some(summary);
        } else {
            row.result = "unverified".into();
            row.note = "Could not compare the installed items before and after the update.".into();
        }
        if let Some((status, note)) = failure {
            row.result = status.into();
            row.warning |= row.bulk.as_ref().is_some_and(|bulk| bulk.updated > 0);
            if !row.note.is_empty() { row.note.push(' '); }
            row.note.push_str(&sanitize_and_redact(&note));
        } else if !partial_failures.is_empty() {
            row.result = "updated".into();
            row.warning = true;
            if !row.note.is_empty() { row.note.push(' '); }
            row.note.push_str(&sanitize_and_redact(&format_partial_failures(&partial_failures)));
        }
        if let Ok(Some(after)) = installed { row.after = sanitize_and_redact(&after.version); }
        return row;
    }

    let target_latest = job
        .latest
        .as_ref()
        .map(|latest| latest.version.as_str())
        .filter(|version| version_known(version));

    match &installed {
        Ok(Some(after)) => {
            row.after = if after.version.trim().is_empty() {
                "unknown".into()
            } else {
                sanitize_and_redact(&after.version)
            };
            row.result = if action.kind == "remove" {
                row.warning = true;
                row.note = "The tool is still installed.".into();
                "unverified".into()
            } else if !version_known(&after.version) {
                row.warning = true;
                row.note = if win_ts_verify {
                    format!(
                        "Tailscale reported an unknown version after {verify_attempts} post-update checks."
                    )
                } else {
                    "Could not confirm the installed version after the updater ran.".into()
                };
                "unverified".into()
            } else {
                let settled_kind = if action.result == "self-updated" { "self-updated" } else { "completed" };
                let remapped = remap_result(settled_kind, &row.channel, &row.before, &row.after, None);
                if action.kind == "migrate" && remapped == "unchanged" {
                    "updated".into()
                } else {
                    remapped
                }
            };
            if action.kind != "remove" && version_known(&after.version) {
                if let Some(latest) = target_latest {
                    let cmp = ver_cmp(&row.channel, latest, &after.version);
                    if cmp == Ordering::Greater {
                        let clean_latest = sanitize_and_redact(latest);
                        if row.result == "unchanged" {
                            row.result = "unverified".into();
                            row.warning = true;
                            row.note = if win_ts_verify {
                                format!(
                                    "Installed version ({}) did not reach target version ({clean_latest}) after {verify_attempts} post-update checks.",
                                    row.after
                                )
                            } else {
                                format!(
                                    "The installed version ({}) did not reach the available version ({clean_latest}).",
                                    row.after
                                )
                            };
                        } else if matches!(row.result.as_str(), "updated" | "installed" | "self-updated") {
                            row.warning = true;
                            let suffix = format!(
                                "Reached {}, below target version {clean_latest}.",
                                row.after
                            );
                            if !row.note.is_empty() { row.note.push(' '); }
                            row.note.push_str(&suffix);
                        } else if row.result == "unverified" {
                            row.warning = true;
                            if row.note.is_empty() {
                                row.note = format!(
                                    "Installed version ({}) is below target version ({clean_latest}).",
                                    row.after
                                );
                            }
                        }
                    } else if win_ts_verify && row.result == "unverified" && row.note.is_empty() {
                        row.note = format!(
                            "Confirmed version {} (target {}), but initial version was unknown.",
                            row.after,
                            sanitize_and_redact(latest)
                        );
                    }
                }
            }
        }
        Ok(None) => {
            row.after = "not installed".into();
            row.result = if action.kind == "remove" { "removed" } else { "unverified" }.into();
            if action.kind != "remove" {
                row.warning = true;
                row.note = if win_ts_verify {
                    format!(
                        "Could not confirm Tailscale installation after {verify_attempts} post-update checks."
                    )
                } else {
                    "Could not confirm installation after the updater ran.".into()
                };
            }
        }
        Err(error) => {
            row.after = "unknown".into();
            row.result = "unverified".into();
            row.note = sanitize_and_redact(&error.to_string());
            row.warning = true;
        }
    }
    if let Some(note) = verify_note {
        if action.kind != "remove" && row.result == "unchanged" {
            row.result = "unverified".into();
            row.warning = true;
        }
        if !row.note.contains(note) {
            if !row.note.is_empty() {
                row.note.push(' ');
            }
            row.note.push_str(note);
        }
    }
    if performed && verify_note.is_none() && action.target.channel == "npm" {
        let npm_install = installed.as_ref().ok().and_then(Option::as_ref);
        if let Err(error) = super::npm_path::finish(&ctx.provider_ctx.paths, action, npm_install, &row.result) {
            row.warning = true;
            row.result = "unverified".into();
            if !row.note.is_empty() { row.note.push(' '); }
            row.note.push_str(&sanitize_and_redact(&format!("Could not finish npm command setup. {error}")));
        }
    }
    if let Some(note) = telemetry_error {
        row.warning = true;
        if row.result != "downgraded" { row.result = "unverified".into(); }
        if !row.note.is_empty() { row.note.push(' '); }
        row.note.push_str(&sanitize_and_redact(&note));
    }
    if !partial_failures.is_empty() {
        row.result = "updated".into();
        row.warning = true;
        if !row.note.is_empty() { row.note.push(' '); }
        row.note.push_str(&sanitize_and_redact(&format_partial_failures(&partial_failures)));
    }
    row.warning |= row.result == "downgraded";
    if win_ts_verify {
        let before_log = if row.before.is_empty() { "unknown" } else { row.before.as_str() };
        let latest_log = target_latest.unwrap_or("unknown");
        log_progress_line(
            progress,
            &action.target.id,
            &format!(
                "Windows Tailscale verification settled ({}): before={before_log} latest={latest_log} after={}",
                row.result, row.after
            ),
            false,
        );
    }
    row
}

async fn cached_outdated(
    ctx: &EngineContext,
    provider: &dyn Provider,
    channel: &str,
    cache: &OutdatedCache,
) -> Arc<Option<HashMap<String, String>>> {
    let cell = {
        let mut map = cache.lock().await;
        Arc::clone(map.entry(channel.to_owned()).or_insert_with(|| Arc::new(OnceCell::new())))
    };
    Arc::clone(
        cell.get_or_init(|| async { Arc::new(provider.outdated(&ctx.provider_ctx).await.ok()) })
            .await,
    )
}

async fn after_system(
    ctx: &EngineContext,
    job: &PlannedJob,
    provider: &dyn Provider,
    progress: &Arc<Mutex<Progress>>,
    system: &BTreeMap<String, String>,
    outdated_cache: &OutdatedCache,
) -> ToolResult {
    let target = &job.action.target;
    let spec = target.spec.split_whitespace().next().unwrap_or(&target.spec);
    if target.channel == "winget" {
        let outcome = progress_lock(progress).winget_results.get(&spec.to_ascii_lowercase()).copied();
        if let Some(outcome) = outcome {
            let mut note = format!("Winget reported {} (0x{:08X}).", outcome.result, outcome.code);
            let needs_restart = winget_needs_restart(outcome.code);
            if needs_restart {
                note.push(' ');
                note.push_str(WINGET_REBOOT_REASON);
            }
            let mut row = make_row(job, outcome.result, &note);
            match provider.installed(&ctx.provider_ctx, target).await {
                Ok(Some(after)) => {
                    row.after = if after.version.trim().is_empty() {
                        "unknown".into()
                    } else {
                        sanitize_and_redact(&after.version)
                    };
                }
                _ if outcome.result == "updated" => row.after = "unknown".into(),
                _ => {}
            }
            if outcome.result == "updated" {
                row.result = remap_result("completed", &target.channel, &row.before, &row.after, None);
                if needs_restart && row.result == "unchanged" {
                    row.result = "unverified".into();
                }
                row.warning |= matches!(row.result.as_str(), "unverified" | "downgraded");
            }
            return row;
        }
    }
    let manager = job.system_manager.as_deref().unwrap_or(&target.channel);
    let system_status = system.get(manager).map(String::as_str);
    if !matches!(system_status, Some("completed" | "updated" | "unchanged")) {
        let note = match system_status {
            Some("failed") => format!("Deferred because system:{manager} failed."),
            Some("deferred") => format!("Deferred because system:{manager} was deferred."),
            Some(other) => format!("Deferred because system:{manager} ended as {other}."),
            None => format!("Deferred because system:{manager} did not run."),
        };
        let mut row = make_row(job, "deferred", &note);
        row.warning = matches!(system_status, Some("failed"));
        return row;
    }
    // The system job invalidates these reads before this stage.
    let outdated = cached_outdated(ctx, provider, &target.channel, outdated_cache).await;
    let installed = provider.installed(&ctx.provider_ctx, target).await;
    let Ok(Some(after)) = installed else {
        let mut row = make_row(job, "unverified", "Could not verify the installed version after the system upgrade.");
        row.warning = true;
        return row;
    };
    let mut row = make_row(job, "deferred", "The system upgrade did not confirm this tool is current.");
    row.after = sanitize_and_redact(&after.version);
    let newer = |latest: &str| ver_cmp(&target.channel, latest, &after.version) == Ordering::Greater;
    let basename = spec.rsplit(['/', ':']).next().unwrap_or(spec);
    if !after.version.is_empty() && after.version != "unknown" {
        match outdated.as_ref() {
            Some(updates) => {
                let pending = updates.iter().find(|(name, _)| [spec, basename, target.id.as_str()].iter()
                    .any(|candidate| name.eq_ignore_ascii_case(candidate))).map(|(_, version)| version);
                if !pending.is_some_and(|version| version.is_empty() || newer(version)) {
                    row.result = remap_result("completed", &target.channel, &row.before, &row.after, None);
                    row.note = format!("Covered by system:{}.", target.channel);
                }
            }
            None => {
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
        let max_bytes = ctx.config.provider_max_bytes;
        let mut tasks = JoinSet::new();
        for step in &action.steps {
            let program = step.program.clone();
            tasks.spawn(async move {
                let output = run_read(&program, &["--list-extensions", "--show-versions"], 30, max_bytes).await.ok()?;
                if output.exit_code != 0 || output.stdout.len() >= max_bytes {
                    return None;
                }
                let mut entries = Vec::new();
                for line in output.stdout.lines() {
                    if let Some((name, version)) = line.trim().rsplit_once('@') {
                        if name.contains('.') && !version.is_empty() {
                            entries.push((format!("{program}:{name}"), version.to_owned()));
                        }
                    }
                }
                Some(entries)
            });
        }
        let mut versions = HashMap::new();
        while let Some(task) = tasks.join_next().await {
            let entries = task.ok()??;
            versions.extend(entries);
        }
        return Some(versions);
    }
    if records.is_empty() && action.target.channel == "rustup" {
        let toolchains = match ctx.provider_ctx.memo.get::<Vec<String>>("provider:rustup:toolchains").await {
            Some(cached) => (*cached).clone(),
            None => {
                let program = &action.steps.first()?.program;
                let output = run_read(program, &["toolchain", "list"], 30, ctx.config.provider_max_bytes).await.ok()?;
                if output.exit_code != 0 || output.stdout.len() >= ctx.config.provider_max_bytes { return None; }
                output.stdout.lines()
                    .filter(|line| line.trim() != "no installed toolchains")
                    .filter_map(|line| line.split_whitespace().next())
                    .map(str::to_owned)
                    .collect()
            }
        };
        let mut versions = HashMap::new();
        for name in toolchains {
            let target = Target { id: name.clone(), spec: name.clone(), channel: "rustup".into(), ..Target::default() };
            if let Some(installed) = provider.installed(&ctx.provider_ctx, &target).await.ok()? {
                versions.insert(name, installed.version);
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
) -> (BulkSummary, bool) {
    let defaults = if channel == "vscode-ext" { ("extension", "extensions") } else { ("tool", "tools") };
    let mut summary = BulkSummary {
        unit_singular: installed.and_then(|value| value.bulk_unit_singular.clone()).unwrap_or_else(|| defaults.0.into()),
        unit_plural: installed.and_then(|value| value.bulk_unit_plural.clone()).unwrap_or_else(|| defaults.1.into()),
        ..BulkSummary::default()
    };
    let mut anomalies = false;
    for (item, version) in &before {
        match after.get(item) {
            Some(new) if version == new => summary.unchanged += 1,
            Some(new) if ver_cmp(channel, new, version) == Ordering::Greater => summary.updated += 1,
            Some(new) if ver_cmp(channel, new, version) == Ordering::Equal => summary.unchanged += 1,
            Some(_) => {
                summary.unchanged += 1;
                anomalies = true;
            }
            None => {
                anomalies = true;
            }
        }
    }
    summary.updated += after.keys().filter(|name| !before.contains_key(*name)).count() as u32;
    (summary, anomalies)
}

fn format_partial_failures(failures: &[String]) -> String {
    const MAX_SHOWN: usize = 3;
    let shown: Vec<String> = failures
        .iter()
        .take(MAX_SHOWN)
        .map(|entry| truncate_utf8_bytes(&sanitize_and_redact(entry), 160).to_owned())
        .collect();
    let count = failures.len();
    let label = if count == 1 { "1 step failed" } else { "steps failed" };
    let mut out = if count == 1 {
        format!("{label}: {}", shown.join("; "))
    } else {
        format!("{count} {label}: {}", shown.join("; "))
    };
    if count > MAX_SHOWN {
        out.push_str(&format!(" (+{} more)", count - MAX_SHOWN));
    }
    out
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
    let mut eligible = Vec::new();
    for name in names {
        let id = format!("pkg:apt:{name}");
        if package_id(&id).is_none() || name.is_empty() || name.starts_with('-') {
            continue;
        }
        let target = Target { id, spec: name, channel: "apt".into(), ..Target::default() };
        if transport(&target)
            || target_policy_reason(&ctx.prefs, &ctx.catalog, ctx.provider_ctx.platform, &target).is_some()
        {
            continue;
        }
        eligible.push(target);
    }
    if eligible.is_empty() {
        ctx.provider_ctx.invalidate_provider("apt").await;
        return row;
    }

    let mut apt_ran = false;
    if eligible.len() > 1 {
        let mut args = vec![
            "install".to_owned(),
            "--only-upgrade".to_owned(),
            "-y".to_owned(),
            "--no-remove".to_owned(),
            "--".to_owned(),
        ];
        args.extend(eligible.iter().map(|target| target.spec.clone()));
        let mut batch_step = Step {
            program: "apt-get".to_owned(),
            args,
            privilege: Privilege::Sudo,
            timeout_secs: Some(7200),
            description: format!("Upgrade {} apt packages", eligible.len()),
            ..Step::default()
        };
        batch_step
            .env
            .insert("DEBIAN_FRONTEND".to_owned(), "noninteractive".to_owned());
        apt_ran = true;
        match run_step(ctx, &job.action.target, &batch_step, progress, options).await {
            Ok(outcome) => {
                row.warning |= outcome.warning;
                row.result = "completed".into();
                ctx.provider_ctx.invalidate_provider("apt").await;
                return row;
            }
            Err(("deferred", note)) => {
                ctx.provider_ctx.invalidate_provider("apt").await;
                return make_row(job, "deferred", &note);
            }
            Err((_, note)) => {
                log_progress_line(
                    progress,
                    &job.action.target.id,
                    &format!("Batched apt-get upgrade failed ({note}); retrying packages individually."),
                    true,
                );
            }
        }
    }

    for target in eligible {
        let action = match provider.update(&ctx.provider_ctx, &target).await {
            Ok(action) if action.result.is_empty() && !action.steps.is_empty() => action,
            Ok(action) => {
                if apt_ran { ctx.provider_ctx.invalidate_provider("apt").await; }
                return make_row(job, "deferred", &action.note);
            }
            Err(err) => {
                if apt_ran { ctx.provider_ctx.invalidate_provider("apt").await; }
                return make_row(job, "failed", &err.to_string());
            }
        };
        for step in &action.steps {
            apt_ran = true;
            match run_step(ctx, &job.action.target, step, progress, options).await {
                Ok(outcome) => row.warning |= outcome.warning,
                Err((status, note)) => {
                    ctx.provider_ctx.invalidate_provider("apt").await;
                    return make_row(job, status, &note);
                }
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
    verify_note: Option<&'static str>,
}

enum KnownExit {
    Settled(&'static str, &'static str, bool),
    ContinueVerify(&'static str, bool),
}

fn known_exit(target: &Target, program: &str, exit_code: i32) -> Option<KnownExit> {
    if target.channel == "windows-update" || target.id == "system:windows-update" {
        return match exit_code {
            10 => Some(KnownExit::Settled("unchanged", "No Windows software updates are waiting.", false)),
            11 => Some(KnownExit::Settled("skipped", "Updates skipped: user input or license agreement required.", false)),
            12 => Some(KnownExit::Settled("deferred", "Restart required before installing Windows updates.", true)),
            3010 => Some(KnownExit::Settled("completed", "Windows updates installed; restart required.", true)),
            3011 => Some(KnownExit::Settled("failed", "Some Windows updates failed; restart required.", true)),
            _ => None,
        };
    }
    let executable = program.rsplit(['/', '\\']).next().unwrap_or(program);
    if exit_code == 2 && (target.channel == "fwupd" || executable == "fwupdmgr") {
        return Some(KnownExit::Settled("unchanged", "No firmware updates are waiting.", false));
    }
    if target.channel == "winget" && target.id != "system:winget" && !target.is_system {
        // ExitStatus::code() is i32, including for Windows HRESULTs with the high bit set.
        return match exit_code as u32 {
            0x8A15002B | 0x8A15004F => Some(KnownExit::Settled("unchanged", "No applicable Winget update was found.", false)),
            0x8A150050 | 0x8A150068 | 0x8A15008E => Some(KnownExit::Settled("skipped", "Winget skipped this package.", false)),
            0x8A15010A => Some(KnownExit::Settled("deferred", "Close the app before updating it with Winget.", false)),
            code if winget_needs_restart(code) => Some(KnownExit::ContinueVerify(WINGET_REBOOT_REASON, true)),
            _ => None,
        };
    }
    None
}

const UPDATES_DISABLED: &str = "updates are disabled by your administrator";

fn is_sudo_prompt(prompt: &str) -> bool {
    let lower = prompt.to_ascii_lowercase();
    lower.contains("password:")
        || lower.contains("password for ")
        || lower.contains("enter passphrase")
        || lower.contains("sudo: a password is required")
        || lower.contains("sudo: a terminal is required")
        || lower.contains("sudo: no tty")
        || lower.contains("sudo: no askpass")
}

/// The `state` and `detail` of the JSON object on the last line an updater printed.
fn reported_state(stdout: &str) -> Option<(String, String)> {
    let line = stdout.lines().rev().map(str::trim).find(|line| !line.is_empty())?;
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    let field = |name| value.get(name).and_then(serde_json::Value::as_str).map(str::trim);
    let detail = truncate_utf8_bytes(field("detail").unwrap_or_default(), 300);
    Some((field("state")?.to_owned(), detail.to_owned()))
}

async fn run_step(
    ctx: &EngineContext, target: &Target, step: &Step, progress: &Arc<Mutex<Progress>>, run: RunOptionsShared,
) -> std::result::Result<StepOutcome, (&'static str, String)> {
    let tool = target.id.as_str();
    let no_sudo = ctx.provider_ctx.no_sudo || ctx.prefs.sudo == "never";
    let uses_sudo = matches!(step.privilege, Privilege::Sudo | Privilege::HelperSudo);
    let prompt = uses_sudo && run.interactive && ctx.prefs.sudo == "prompt" && !no_sudo && !platform::is_root();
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

    if step.installer_url.is_some() {
        crate::providers::vendor_recipe::prepare_installer_step(&ctx.provider_ctx, target, step)
            .await
            .map_err(|err| ("failed", err.to_string()))?;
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
    {
        let mut progress = progress_lock(progress);
        progress.any_step_ran = true;
        if !target.channel.is_empty() {
            progress.updated_channels.insert(target.channel.clone());
        }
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
        ..RunOptions::default()
    };
    let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let limit = ctx.config.provider_max_bytes;
    let sink = Arc::clone(progress);
    let callback_tool = tool.to_owned();
    let output = run_command(program, &args, &opts, Some(Arc::new(move |line, stderr| {
        use std::sync::atomic::Ordering::Relaxed;
        let prior = seen.fetch_add(line.len().saturating_add(1), Relaxed);
        if prior < limit {
            log_progress_line(&sink, &callback_tool, truncate_utf8_bytes(line, limit - prior), stderr);
        }
    }))).await;
    let output = output.map_err(|err| ("failed", err.to_string()))?;
    if tool == "system:winget" {
        let mut progress = progress_lock(progress);
        if !output.timed_out && !output.idle_timed_out && winget_needs_restart(output.exit_code as u32) {
            progress.reboot_reasons.insert(WINGET_REBOOT_REASON);
        }
        // Combined output can interleave stderr with stdout in the middle of a line.
        for (id, result) in output.combined.lines().chain(output.stdout.lines()).filter_map(parse_winget_result) {
            if winget_needs_restart(result.code) {
                progress.reboot_reasons.insert(WINGET_REBOOT_REASON);
            }
            progress.winget_results.insert(id.to_ascii_lowercase(), result);
        }
    }
    let lower = output.combined.to_ascii_lowercase();
    let needs_sudo = output.exit_code != 0
        && (lower.contains("sudo: a password is required")
            || lower.contains("sudo: a terminal is required")
            || lower.contains("sudo: no tty")
            || lower.contains("sudo: no askpass"));
    let sudo_prompt = uses_sudo
        && output.prompt_detected.as_deref().is_some_and(is_sudo_prompt);
    if needs_sudo || sudo_prompt {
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
    if step.reports_state {
        if let Some((state, detail)) = reported_state(&output.stdout) {
            let note = if detail.is_empty() { format!("{} reported {state}.", step.description) } else { detail };
            match state.as_str() {
                "held" => return Err(("deferred", note)),
                "failed" => return Err(("failed", note)),
                _ => {}
            }
        }
    }
    if lower.contains(UPDATES_DISABLED) {
        // Claude Code prints this and still exits 0 when DISABLE_UPDATES is set.
        return Err(("deferred", "This copy has updates turned off, so its updater did nothing.".into()));
    }
    let allowed_exit = !output.timed_out
        && !output.idle_timed_out
        && output.prompt_detected.is_none()
        && step.allow_exit_codes.contains(&output.exit_code);
    if !allowed_exit {
        if let Some(exit) = known_exit(target, &step.program, output.exit_code) {
            let warning = has_real_warning(&output.combined);
            return Ok(match exit {
                KnownExit::Settled(result, note, reboot_needed) => {
                    if reboot_needed {
                        progress_lock(progress).reboot_reasons.insert(note);
                    }
                    StepOutcome { warning, settled: Some((result, note)), verify_note: None }
                }
                KnownExit::ContinueVerify(note, reboot_needed) => {
                    if reboot_needed {
                        progress_lock(progress).reboot_reasons.insert(note);
                    }
                    StepOutcome { warning, settled: None, verify_note: Some(note) }
                }
            });
        }
    }
    if output.exit_code != 0 && !allowed_exit {
        let detail = output.combined.lines().rev().find(|line| !line.trim().is_empty())
            .map(|line| truncate_utf8_bytes(line.trim(), 300)).unwrap_or("");
        return Err(("failed", format!("{} exited with status {}. {detail}", step.description, output.exit_code)));
    }
    let npm_script_policy = target.channel == "npm" && !step.reports_state
        && matches!(step.args.as_slice(), [op, flag, _, global, ..]
            if op == "install" && flag == "--prefix" && global == "-g")
        && step.args.iter().any(|arg| arg.starts_with("--allow-scripts="));
    Ok(StepOutcome {
        warning: super::report::step_has_warning(&output.combined, npm_script_policy),
        ..StepOutcome::default()
    })
}

async fn reboot_status(ctx: &EngineContext, jobs: &[PlannedJob]) -> Option<RebootStatus> {
    let mut reboot = RebootStatus::default();
    let mut reasons = Vec::new();
    let mut seen = BTreeSet::new();
    for job in jobs.iter().filter(|job| job.action.target.is_system) {
        if !seen.insert(job.action.target.channel.as_str()) { continue; }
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
