//! Windows package managers and Windows Update Agent.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde::Deserialize;

use super::{
    BoxFuture, Provider, ProviderContext, empty_action, is_transport_last, make_step,
    single_step_action,
};
use crate::error::{AiupError, Result};
use crate::model::{
    Action, ExecutionLane, Installed, Latest, PackageRecord, PlatformKind, Privilege, RebootStatus,
    Step, Target,
};
use crate::platform::{
    self,
    proc::{RunOptions, RunOutput, run_command, run_read},
};
use crate::versions::version_is_greater;

const READ_TIMEOUT: u64 = 120;
const STEP_TIMEOUT: u64 = 3600;
const WINGET_SYSTEM_STEP_TIMEOUT: u64 = 420;
const WINGET_SINGLE_STEP_TIMEOUT: u64 = 600;
const WINGET_IDLE_TIMEOUT: u64 = 180;
const MAX_OUTPUT: usize = 8 * 1024 * 1024;

/// Providers available for registration on Windows.
pub fn providers() -> Vec<Arc<dyn Provider>> {
    vec![
        Arc::new(WingetProvider),
        Arc::new(ScoopProvider),
        Arc::new(ChocoProvider),
        Arc::new(AppxProvider),
        Arc::new(WindowsUpdateProvider),
    ]
}

fn args(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn package_spec(target: &Target) -> &str {
    let spec = target.spec.trim();
    if spec.is_empty() { target.id.trim() } else { spec }
}

fn valid_package_token(token: &str) -> bool {
    token.starts_with(|ch: char| ch.is_ascii_alphanumeric())
        && token.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'+' | b'-')
        })
}

fn system_target(provider: &str) -> Target {
    Target {
        id: provider.into(),
        channel: provider.into(),
        spec: provider.into(),
        label: provider.into(),
        is_system: true,
        ..Target::default()
    }
}

fn record(manager: &str, name: String, version: String) -> PackageRecord {
    PackageRecord { manager: manager.into(), name, version, explicit: true, ..PackageRecord::default() }
}

fn installed_record(record: &PackageRecord) -> Installed {
    Installed {
        version: record.version.clone(),
        path: record.path.clone(),
        channel: record.manager.clone(),
        ..Installed::default()
    }
}

fn latest_record(source: &str, version: &str) -> Latest {
    Latest { source: source.into(), version: version.into(), checked: true, ..Latest::default() }
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).filter(|value| !value.is_empty()).map(PathBuf::from)
}

fn program(ctx: &ProviderContext, name: &str) -> Option<String> {
    if ctx.platform != PlatformKind::Windows {
        return None;
    }
    platform::which(name).and_then(|path| path.into_os_string().into_string().ok())
}

fn powershell(ctx: &ProviderContext) -> Option<String> {
    if ctx.platform != PlatformKind::Windows {
        return None;
    }
    env_path("SystemRoot")
        .or_else(|| env_path("windir"))
        .map(|path| path.join(r"System32\WindowsPowerShell\v1.0\powershell.exe"))
        .filter(|path| path.is_file())
        .and_then(|path| path.into_os_string().into_string().ok())
        .or_else(|| program(ctx, "powershell.exe"))
}

fn encode_powershell(script: &str) -> String {
    #[cfg(windows)]
    {
        crate::platform::windows::encode_powershell_command(script)
    }
    #[cfg(not(windows))]
    {
        // The provider registry still compiles on other platforms.
        let _ = script;
        String::new()
    }
}

const PS_PRELUDE: &str = r#"
$ErrorActionPreference='Stop'
$ProgressPreference='SilentlyContinue'
[Console]::OutputEncoding=New-Object Text.UTF8Encoding $false
"#;

fn powershell_args(script: &str) -> Vec<String> {
    let script = format!("{PS_PRELUDE}{script}");
    let encoded = encode_powershell(&script);
    args(&["-NoProfile", "-NonInteractive", "-EncodedCommand", &encoded])
}

pub(super) fn powershell_env(exe: &str) -> BTreeMap<String, String> {
    let Some(module_path) = std::env::var_os("PSModulePath") else {
        return BTreeMap::new();
    };
    let mut kept = Vec::new();
    let mut removed = false;
    for entry in std::env::split_paths(&module_path) {
        if entry.to_string_lossy().split(['\\', '/']).any(|part| part.eq_ignore_ascii_case("PowerShell")) {
            removed = true;
        } else if !entry.as_os_str().is_empty() {
            kept.push(entry);
        }
    }
    if !removed {
        return BTreeMap::new();
    }
    if kept.is_empty() {
        if let Some(parent) = Path::new(exe).parent() {
            kept.push(parent.join("Modules"));
        }
    }
    std::env::join_paths(kept)
        .ok()
        .and_then(|path| path.into_string().ok())
        .map(|path| BTreeMap::from([("PSModulePath".into(), path)]))
        .unwrap_or_default()
}

async fn powershell_read(exe: &str, script: &str, timeout_secs: u64) -> Result<RunOutput> {
    let options = RunOptions {
        env: powershell_env(exe).into_iter().collect(),
        timeout_secs,
        max_bytes: MAX_OUTPUT,
        detach_tty: true,
        detect_prompts: false,
        capture_combined: false,
        ..RunOptions::default()
    };
    run_command(exe, &powershell_args(script), &options, None).await
}

fn read_status(output: &RunOutput, description: &str, ok_codes: &[i32]) -> Result<()> {
    if output.timed_out {
        return Err(AiupError::Timeout(format!("{description} timed out")));
    }
    if !ok_codes.contains(&output.exit_code) {
        return Err(AiupError::Other(format!(
            "{description} exited with code 0x{:08X}",
            output.exit_code as u32
        )));
    }
    Ok(())
}

/// Split off console redraws and remove terminal escape sequences without touching column spacing.
fn console_lines(output: &str) -> Vec<String> {
    output.split(['\r', '\n']).filter_map(|line| {
        let mut chars = line.trim_start_matches('\u{feff}').chars();
        let mut clean = String::new();
        while let Some(ch) = chars.next() {
            if ch != '\u{1b}' {
                clean.push(ch);
                continue;
            }
            match chars.next() {
                Some('[') => {
                    for part in chars.by_ref() {
                        if ('@'..='~').contains(&part) { break; }
                    }
                }
                Some(']') => {
                    let mut escape = false;
                    for part in chars.by_ref() {
                        if part == '\u{7}' || (escape && part == '\\') { break; }
                        escape = part == '\u{1b}';
                    }
                }
                _ => {}
            }
        }
        let trimmed = clean.trim();
        if trimmed.is_empty()
            || (trimmed.bytes().all(|b| matches!(b, b'-' | b'\\' | b'|' | b'/'))
                && !winget_separator(trimmed))
        {
            return None;
        }
        Some(clean.trim_end().to_owned())
    }).collect()
}

struct WingetProvider;

const WINGET_READ_FLAGS: &[&str] = &["--accept-source-agreements", "--disable-interactivity"];
const WINGET_EMPTY_CODES: &[i32] = &[0, 0x8A15_0014u32 as i32, 0x8A15_002Bu32 as i32];
const WINGET_UPGRADE_OK_CODES: &[i32] = &[
    0x8A15_002Bu32 as i32,
    0x8A15_004Fu32 as i32,
    0x8A15_0050u32 as i32,
    0x8A15_0068u32 as i32,
    0x8A15_008Eu32 as i32,
    0x8A15_0109u32 as i32,
    0x8A15_010Au32 as i32,
    0x8A15_010Bu32 as i32,
];
// Refreshing package lists cannot repair an inaccessible executable in this session.
pub(crate) const WINGET_LAUNCH_ERROR_KEY: &str = "session:winget:launch_error";
const WINGET_LAUNCH_GATE_KEY: &str = "session:winget:launch_gate";

#[derive(Debug, Clone)]
pub(crate) struct WingetLaunchError {
    pub(crate) message: String,
    pub(crate) ssh_session_blocked: bool,
}

struct WingetLaunchGate {
    ready: AtomicBool,
    initial: tokio::sync::Mutex<()>,
}

impl WingetLaunchGate {
    fn new() -> Self {
        Self {
            ready: AtomicBool::new(false),
            initial: tokio::sync::Mutex::new(()),
        }
    }
}

async fn winget_launch_gate(ctx: &ProviderContext) -> Result<Arc<WingetLaunchGate>> {
    ctx.memo
        .get_or_try_init(WINGET_LAUNCH_GATE_KEY, || async { Ok(WingetLaunchGate::new()) })
        .await
}

fn is_winget_launch_1920(err: &AiupError) -> bool {
    matches!(err, AiupError::Io(io_err) if io_err.raw_os_error() == Some(1920))
}

fn winget_launch_1920_error(ctx: &ProviderContext, exe: &str) -> WingetLaunchError {
    let is_alias = exe.to_ascii_lowercase().contains("windowsapps");
    let ssh_session_blocked = is_alias && ctx.is_ssh();
    let message = match (is_alias, ctx.is_ssh()) {
        (true, true) => "Windows could not start winget over SSH (os error 1920). The WindowsApps alias may be inaccessible in this session. Try a local terminal.".into(),
        (true, false) => "Windows could not start winget (os error 1920). Check the WindowsApps alias and App Installer.".into(),
        (false, _) => "Windows could not start winget.exe (os error 1920). Check the executable and App Installer.".into(),
    };
    WingetLaunchError {
        message,
        ssh_session_blocked,
    }
}

async fn remembered_winget_launch_error(ctx: &ProviderContext) -> Option<WingetLaunchError> {
    ctx.memo
        .get::<WingetLaunchError>(WINGET_LAUNCH_ERROR_KEY)
        .await
        .map(|err| (*err).clone())
}

async fn winget_read(
    ctx: &ProviderContext,
    exe: &str,
    argv: &[&str],
    description: &str,
) -> Result<RunOutput> {
    if let Some(err) = remembered_winget_launch_error(ctx).await {
        return Err(AiupError::Other(err.message));
    }
    let gate = winget_launch_gate(ctx).await?;
    let initial_guard = if gate.ready.load(Ordering::Acquire) {
        None
    } else {
        let guard = gate.initial.lock().await;
        if let Some(err) = remembered_winget_launch_error(ctx).await {
            return Err(AiupError::Other(err.message));
        }
        if gate.ready.load(Ordering::Acquire) {
            drop(guard);
            None
        } else {
            Some(guard)
        }
    };
    match run_read(exe, argv, READ_TIMEOUT, MAX_OUTPUT).await {
        Ok(output) => {
            read_status(&output, description, WINGET_EMPTY_CODES)?;
            if initial_guard.is_some() {
                gate.ready.store(true, Ordering::Release);
            }
            Ok(output)
        }
        Err(err) if is_winget_launch_1920(&err) => {
            let launch = winget_launch_1920_error(ctx, exe);
            let message = launch.message.clone();
            ctx.memo.insert(WINGET_LAUNCH_ERROR_KEY, launch).await;
            Err(AiupError::Other(message))
        }
        Err(err) => Err(err),
    }
}

fn winget(ctx: &ProviderContext) -> Option<String> {
    if ctx.platform != PlatformKind::Windows {
        return None;
    }
    program(ctx, "winget").or_else(|| {
        let path = env_path("LOCALAPPDATA")?.join(r"Microsoft\WindowsApps\winget.exe");
        // An App Execution Alias can be visible through symlink_metadata only.
        let path = path.into_os_string().into_string().ok()?;
        program(ctx, &path)
    })
}

fn winget_spec(target: &Target) -> Option<(&'static str, &str)> {
    let spec = package_spec(target);
    if let Some((source, id)) = spec.split_once(':') {
        let id = id.trim();
        return (source.eq_ignore_ascii_case("msstore")
            && (6..=20).contains(&id.len())
            && id.bytes().all(|ch| ch.is_ascii_alphanumeric()))
            .then_some(("msstore", id));
    }
    (valid_package_token(spec) && spec.contains('.')).then_some(("winget", spec))
}

#[derive(Clone)]
struct WingetRow {
    id: String,
    version: String,
    available: String,
    id_truncated: bool,
}

// Winget pads the name column in terminal cells, including wide CJK characters.
fn winget_char_width(ch: char) -> usize {
    match ch {
        '\u{0300}'..='\u{036f}' | '\u{1ab0}'..='\u{1aff}' | '\u{fe00}'..='\u{fe0f}' => 0,
        '\u{1100}'..='\u{115f}' | '\u{2329}'..='\u{232a}' | '\u{2e80}'..='\u{303e}'
        | '\u{3040}'..='\u{a4cf}' | '\u{ac00}'..='\u{d7a3}' | '\u{f900}'..='\u{faff}'
        | '\u{fe10}'..='\u{fe19}' | '\u{fe30}'..='\u{fe6f}' | '\u{ff01}'..='\u{ff60}'
        | '\u{ffe0}'..='\u{ffe6}' | '\u{1f300}'..='\u{1faff}' | '\u{20000}'..='\u{3fffd}' => 2,
        _ => 1,
    }
}

fn table_cells(line: &str, starts: &[usize]) -> Vec<String> {
    let mut cells = vec![String::new(); starts.len()];
    let mut column = 0;
    let mut position = 0;
    for ch in line.chars() {
        while column + 1 < starts.len() && position >= starts[column + 1] {
            column += 1;
        }
        cells[column].push(ch);
        position += winget_char_width(ch);
    }
    cells
}

fn winget_columns(header: &str, rows: &[String]) -> Vec<usize> {
    let mut starts = Vec::new();
    let mut position = 0;
    let mut was_space = true;
    for ch in header.chars() {
        let space = ch.is_whitespace();
        if !space && was_space {
            starts.push(position);
        }
        was_space = space;
        position += winget_char_width(ch);
    }
    if starts.len() > 5 {
        // Translated headings can contain several words. Keep boundaries with
        // padding in the data rows.
        starts.retain(|&start| {
            start == 0 || rows.iter().filter(|row| {
                let mut position = 0;
                for ch in row.chars() {
                    position += winget_char_width(ch);
                    if position >= start {
                        return !ch.is_whitespace();
                    }
                }
                false
            }).count() * 2 <= rows.len()
        });
    }
    starts
}

fn winget_version(cell: &str) -> &str {
    let value = cell.trim();
    if value.starts_with(['<', '>'])
        || value.ends_with('…')
        || value.ends_with("...")
        || value.chars().any(char::is_whitespace)
        || !value.bytes().any(|ch| ch.is_ascii_digit())
    {
        ""
    } else {
        value
    }
}

fn winget_separator(line: &str) -> bool {
    let line = line.trim();
    line.len() >= 4 && line.bytes().all(|ch| ch == b'-')
}

fn parse_winget(output: &str, upgrades: bool) -> Vec<WingetRow> {
    let lines = console_lines(output);
    let Some(separator) = lines.iter().position(|line| winget_separator(line)) else {
        return Vec::new();
    };
    let Some(header) = separator.checked_sub(1) else {
        return Vec::new();
    };
    if upgrades && lines[..header].iter().any(|line| {
        let line = line.to_ascii_lowercase();
        line.contains("explicitly upgraded") || line.contains("explicit targeting") || line.contains("are pinned")
    }) {
        return Vec::new();
    }
    let body = &lines[separator + 1..];
    // A separate table after the main upgrade list contains packages that
    // require explicit targeting (such as pins). Never target those in bulk.
    let end = body.iter().position(|line| winget_separator(line))
        .map_or(body.len(), |next| next.saturating_sub(1));
    let body = &body[..end];
    let starts = winget_columns(&lines[header], body);
    if !(3..=5).contains(&starts.len()) || (upgrades && starts.len() < 4) {
        return Vec::new();
    }
    body.iter().filter_map(|line| {
        let cells = table_cells(line, &starts);
        let id = cells[1].trim();
        let shortened = id.strip_suffix('…').or_else(|| id.strip_suffix("..."));
        let id = shortened.unwrap_or(id);
        let current = cells[2].trim();
        let version = winget_version(current);
        let available = cells.get(3).map_or("", |value| winget_version(value));
        if !valid_package_token(id) || current.is_empty() || cells[0].trim().is_empty()
            || (upgrades && (shortened.is_some() || version.is_empty() || available.is_empty()))
        {
            return None;
        }
        Some(WingetRow {
            id: id.into(),
            version: version.into(),
            available: available.into(),
            id_truncated: shortened.is_some(),
        })
    }).collect()
}

impl WingetProvider {
    async fn rows(&self, ctx: &ProviderContext, upgrades: bool) -> Result<Arc<Vec<WingetRow>>> {
        if let Some(err) = remembered_winget_launch_error(ctx).await {
            return Err(AiupError::Other(err.message));
        }
        let (key, verb) = if upgrades {
            ("provider:winget:outdated", "upgrade")
        } else {
            ("provider:winget:list", "list")
        };
        ctx.memo.get_or_try_init(key, || async {
            let Some(exe) = winget(ctx) else { return Ok(Vec::new()); };
            let mut argv = vec![verb, "--source", "winget"];
            argv.extend_from_slice(WINGET_READ_FLAGS);
            let output = winget_read(ctx, &exe, &argv, "winget").await?;
            Ok(parse_winget(&output.stdout, upgrades))
        }).await
    }

    async fn action(&self, ctx: &ProviderContext, target: &Target, kind: &str, verb: &str) -> Result<Action> {
        if let Some(err) = remembered_winget_launch_error(ctx).await {
            if err.ssh_session_blocked {
                return Ok(empty_action(target, kind, err.message, Some("deferred")));
            }
            return Err(AiupError::Other(err.message));
        }
        let exe = winget(ctx).ok_or_else(|| AiupError::PlatformUnsupported("Winget is unavailable.".into()))?;
        let (source, id) = winget_spec(target)
            .ok_or_else(|| AiupError::Usage("Expected a Winget package ID or msstore:<ID>".into()))?;
        let mut argv = args(&[verb, "--id", id, "--exact", "--source", source, "--silent"]);
        // The uninstall command only accepts source agreements.
        if verb != "uninstall" {
            argv.push("--accept-package-agreements".into());
        }
        argv.extend(args(WINGET_READ_FLAGS));
        if verb == "install" {
            argv.push("--no-upgrade".into());
        }
        let lane = if is_transport_last(&target.id, id) {
            ExecutionLane::TransportLast
        } else {
            ExecutionLane::System
        };
        let mut step = make_step(
            exe,
            argv,
            Privilege::None,
            WINGET_SINGLE_STEP_TIMEOUT,
            format!("winget {verb} {id}"),
        );
        step.idle_timeout_secs = Some(WINGET_IDLE_TIMEOUT);
        if verb == "upgrade" {
            step.allow_exit_codes = WINGET_UPGRADE_OK_CODES.to_vec();
        }
        Ok(single_step_action(target, kind, step, lane))
    }
}

impl Provider for WingetProvider {
    fn name(&self) -> &'static str { "winget" }

    fn is_available<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, bool> {
        Box::pin(async move { winget(ctx).is_some() })
    }

    fn installed<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target)
        -> BoxFuture<'a, Result<Option<Installed>>>
    {
        Box::pin(async move {
            let Some((source, id)) = winget_spec(target) else { return Ok(None); };
            if source == "winget" {
                let rows = self.rows(ctx, false).await?;
                if let Some(row) = rows.iter().find(|row| !row.id_truncated && row.id.eq_ignore_ascii_case(id)) {
                    return Ok(Some(Installed {
                        version: row.version.clone(), channel: self.name().into(), ..Installed::default()
                    }));
                }
                let id_lower = id.to_ascii_lowercase();
                if !rows.iter().any(|row| {
                    row.id_truncated && id_lower.starts_with(row.id.to_ascii_lowercase().as_str())
                }) {
                    return Ok(None);
                }
            }
            // A narrow read also recovers IDs truncated in the bulk table.
            if let Some(err) = remembered_winget_launch_error(ctx).await {
                return Err(AiupError::Other(err.message));
            }
            let key = format!("provider:winget:item:{source}:{}", id.to_ascii_lowercase());
            let row = ctx.memo.get_or_try_init(&key, || async {
                let Some(exe) = winget(ctx) else { return Ok(None); };
                let mut argv = vec!["list", "--id", id, "--exact", "--source", source];
                argv.extend_from_slice(WINGET_READ_FLAGS);
                let output = winget_read(ctx, &exe, &argv, "winget list").await?;
                Ok(parse_winget(&output.stdout, false).into_iter()
                    .find(|row| !row.id_truncated && row.id.eq_ignore_ascii_case(id)))
            }).await?;
            Ok(row.as_ref().as_ref().map(|row| Installed {
                version: row.version.clone(), channel: self.name().into(), ..Installed::default()
            }))
        })
    }

    fn latest<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target)
        -> BoxFuture<'a, Result<Option<Latest>>>
    {
        Box::pin(async move {
            let Some(("winget", id)) = winget_spec(target) else { return Ok(None); };
            let rows = self.rows(ctx, true).await?;
            if let Some(row) = rows.iter().find(|row| row.id.eq_ignore_ascii_case(id)) {
                return Ok(Some(latest_record(self.name(), &row.available)));
            }
            Ok(self.installed(ctx, target).await?.filter(|package| !package.version.is_empty())
                .map(|package| latest_record(self.name(), &package.version)))
        })
    }

    fn outdated<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, Result<HashMap<String, String>>> {
        Box::pin(async move {
            Ok(self.rows(ctx, true).await?.iter()
                .map(|row| (row.id.clone(), row.available.clone())).collect())
        })
    }

    fn extras<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, Result<Vec<PackageRecord>>> {
        Box::pin(async move {
            let mut packages: BTreeMap<String, PackageRecord> = BTreeMap::new();
            for row in self.rows(ctx, false).await?.iter().filter(|row| !row.id_truncated) {
                let key = row.id.to_ascii_lowercase();
                if packages.get(&key).is_some_and(|old| !version_is_greater(&row.version, &old.version)) {
                    continue;
                }
                packages.insert(key, record(self.name(), row.id.clone(), row.version.clone()));
            }
            Ok(packages.into_values().collect())
        })
    }

    fn prefetch<'a>(&'a self, ctx: &'a ProviderContext, _targets: &'a [Target]) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { self.rows(ctx, false).await.map(|_| ()) })
    }

    fn install<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(async move { self.action(ctx, target, "install", "install").await })
    }

    fn update<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(async move { self.action(ctx, target, "update", "upgrade").await })
    }

    fn remove<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(async move { self.action(ctx, target, "remove", "uninstall").await })
    }

    fn system_upgrade<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, Result<Option<Action>>> {
        Box::pin(async move {
            let target = system_target(self.name());
            if let Some(err) = remembered_winget_launch_error(ctx).await {
                if err.ssh_session_blocked {
                    return Ok(Some(empty_action(&target, "update", err.message, Some("deferred"))));
                }
                return Err(AiupError::Other(err.message));
            }
            let Some(exe) = winget(ctx) else { return Ok(None); };
            let outdated = match self.outdated(ctx).await {
                Ok(outdated) => outdated,
                Err(err) => {
                    if let Some(launch) = remembered_winget_launch_error(ctx).await {
                        if launch.ssh_session_blocked {
                            return Ok(Some(empty_action(
                                &target,
                                "update",
                                launch.message,
                                Some("deferred"),
                            )));
                        }
                    }
                    return Err(err);
                }
            };
            let (mut ids, mut transport): (Vec<_>, Vec<_>) = outdated.into_keys()
                .partition(|id| !is_transport_last(id, id));
            let remote = ctx.is_ssh() || ctx.fleet_coordinator;
            let deferred = remote && !transport.is_empty();
            if ids.is_empty() && (remote || transport.is_empty()) {
                let note = if deferred {
                    "Tailscale is reserved for the final transport update."
                } else {
                    "No Winget upgrades are available."
                };
                return Ok(Some(empty_action(&target, "update", note, Some("skipped"))));
            }
            ids.sort_unstable_by_key(|id| id.to_ascii_lowercase());
            ids.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
            let lane = if !remote && !transport.is_empty() {
                transport.sort_unstable_by_key(|id| id.to_ascii_lowercase());
                transport.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
                ids.extend(transport);
                ExecutionLane::TransportLast
            } else {
                ExecutionLane::System
            };
            let steps: Vec<Step> = ids
                .into_iter()
                .map(|id| {
                    let mut step = make_step(
                        exe.as_str(),
                        args(&[
                            "upgrade",
                            "--id",
                            &id,
                            "--exact",
                            "--source",
                            "winget",
                            "--accept-package-agreements",
                            "--accept-source-agreements",
                            "--silent",
                            "--disable-interactivity",
                        ]),
                        Privilege::None,
                        WINGET_SYSTEM_STEP_TIMEOUT,
                        format!("winget upgrade {id}"),
                    );
                    step.idle_timeout_secs = Some(WINGET_IDLE_TIMEOUT);
                    step.continue_on_error = true;
                    step.allow_exit_codes = WINGET_UPGRADE_OK_CODES.to_vec();
                    step
                })
                .collect();
            let mut action = Action {
                target,
                kind: "update".to_owned(),
                steps,
                note: String::new(),
                result: String::new(),
                system_covered: false,
                lane,
            };
            if deferred {
                action.note = "Tailscale is reserved for the final transport update.".into();
            }
            Ok(Some(action))
        })
    }
}

struct ScoopProvider;

#[derive(Clone)]
struct ScoopApp {
    name: String,
    version: String,
    bucket: String,
    path: Option<PathBuf>,
    global: bool,
    held: bool,
}

pub(crate) fn scoop_roots() -> (Option<PathBuf>, Option<PathBuf>) {
    let home = env_path("USERPROFILE");
    let config = env_path("XDG_CONFIG_HOME")
        .or_else(|| home.as_ref().map(|path| path.join(".config")))
        .and_then(|path| fs::read(path.join("scoop").join("config.json")).ok())
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
    let configured = |key: &str| {
        config.as_ref()?.get(key)?.as_str().map(PathBuf::from).filter(|path| path.is_absolute())
    };
    let user = env_path("SCOOP").or_else(|| configured("root_path"))
        .or_else(|| home.map(|path| path.join("scoop")));
    let global = env_path("SCOOP_GLOBAL").or_else(|| configured("global_path"))
        .or_else(|| env_path("ProgramData").map(|path| path.join("scoop")));
    (user, global)
}

fn scoop_command(ctx: &ProviderContext) -> Option<(String, Vec<String>)> {
    if ctx.platform != PlatformKind::Windows {
        return None;
    }
    let found = program(ctx, "scoop");
    if let Some(exe) = found.as_ref() {
        if !Path::new(exe).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("ps1")) {
            return Some((exe.clone(), Vec::new()));
        }
    }
    let script = found.or_else(|| {
        let path = scoop_roots().0?.join(r"apps\scoop\current\bin\scoop.ps1");
        if !path.is_file() {
            return None;
        }
        path.into_os_string().into_string().ok()
    })?;
    let exe = powershell(ctx)?;
    let argv = args(&["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File", &script]);
    Some((exe, argv))
}

fn scoop_spec(target: &Target) -> Option<(Option<&str>, &str)> {
    let spec = package_spec(target);
    let (bucket, app) = spec.split_once('/').map_or((None, spec), |(bucket, app)| (Some(bucket), app));
    (valid_package_token(app) && bucket.is_none_or(valid_package_token)).then_some((bucket, app))
}

#[derive(Deserialize)]
struct ScoopManifest {
    version: String,
}

#[derive(Default, Deserialize)]
struct ScoopInstall {
    #[serde(default)]
    bucket: Option<String>,
    #[serde(default)]
    hold: Option<bool>,
}

fn scan_scoop_root(root: &Path, global: bool, apps: &mut Vec<ScoopApp>) -> bool {
    let entries = match fs::read_dir(root.join("apps")) {
        Ok(entries) => entries,
        Err(error) => return global && error.kind() == io::ErrorKind::NotFound,
    };
    let mut complete = true;
    for entry in entries {
        let Ok(entry) = entry else {
            complete = false;
            continue;
        };
        let Ok(name) = entry.file_name().into_string() else { continue; };
        if !valid_package_token(&name) || name.eq_ignore_ascii_case("scoop") {
            continue;
        }
        let current = entry.path().join("current");
        match current.try_exists() {
            Ok(false) => continue,
            Ok(true) => {}
            Err(_) => {
                complete = false;
                continue;
            }
        }
        let Some(manifest) = fs::read(current.join("manifest.json")).ok()
            .and_then(|data| serde_json::from_slice::<ScoopManifest>(&data).ok())
        else {
            complete = false;
            continue;
        };
        let install = fs::read(current.join("install.json")).ok()
            .and_then(|data| serde_json::from_slice::<ScoopInstall>(&data).ok())
            .unwrap_or_default();
        apps.push(ScoopApp {
            name,
            version: manifest.version,
            bucket: install.bucket.unwrap_or_default(),
            path: Some(current),
            global,
            held: install.hold.unwrap_or(false),
        });
    }
    complete
}

fn dash_columns(line: &str) -> Option<Vec<usize>> {
    let columns: Vec<_> = line.match_indices('-')
        .filter_map(|(index, _)| {
            (index == 0 || line.as_bytes()[index - 1].is_ascii_whitespace()).then_some(index)
        })
        .collect();
    (columns.len() >= 3 && line.bytes().all(|ch| ch == b'-' || ch.is_ascii_whitespace()))
        .then_some(columns)
}

fn scoop_table(output: &str) -> Vec<Vec<String>> {
    let lines = console_lines(output);
    let Some((index, columns)) = lines.iter().enumerate().find_map(|(index, line)| {
        dash_columns(line).map(|columns| (index, columns))
    }) else { return Vec::new(); };
    lines[index + 1..].iter().filter_map(|line| {
        let cells: Vec<_> = table_cells(line, &columns).into_iter()
            .map(|cell| cell.trim().to_owned()).collect();
        (valid_package_token(&cells[0]) && !cells[1].is_empty()).then_some(cells)
    }).collect()
}

async fn scoop_read(exe: &str, prefix: &[String], verb: &str) -> Result<RunOutput> {
    let output = if prefix.is_empty() {
        run_read(exe, &[verb], READ_TIMEOUT, MAX_OUTPUT).await?
    } else {
        let mut argv = prefix.to_vec();
        argv.push(verb.into());
        let options = RunOptions {
            env: powershell_env(exe).into_iter().collect(),
            timeout_secs: READ_TIMEOUT,
            max_bytes: MAX_OUTPUT,
            detach_tty: true,
            detect_prompts: false,
            capture_combined: false,
            ..RunOptions::default()
        };
        run_command(exe, &argv, &options, None).await?
    };
    read_status(&output, &format!("scoop {verb}"), &[0])?;
    Ok(output)
}

impl ScoopProvider {
    async fn apps(&self, ctx: &ProviderContext) -> Result<Arc<Vec<ScoopApp>>> {
        ctx.memo.get_or_try_init("provider:scoop:list", || async {
            let Some((exe, prefix)) = scoop_command(ctx) else { return Ok(Vec::new()); };
            let (user, global) = scoop_roots();
            let mut apps = Vec::new();
            let user_complete = user.as_ref().is_some_and(|path| scan_scoop_root(path, false, &mut apps));
            let global_complete = global.as_ref().is_none_or(|path| scan_scoop_root(path, true, &mut apps));
            if !(user_complete && global_complete) {
                let output = match scoop_read(&exe, &prefix, "list").await {
                    Ok(output) => Some(output),
                    Err(error) if apps.is_empty() => return Err(error),
                    Err(_) => None,
                };
                if let Some(output) = output {
                    for row in scoop_table(&output.stdout) {
                        let info = row.iter().skip(3).map(String::as_str).collect::<Vec<_>>().join(" ");
                        let global = info.split_whitespace().any(|word| word.eq_ignore_ascii_case("global"));
                        if apps.iter().any(|app| app.name.eq_ignore_ascii_case(&row[0]) && app.global == global) {
                            continue;
                        }
                        apps.push(ScoopApp {
                            name: row[0].clone(),
                            version: row[1].clone(),
                            bucket: row[2].clone(),
                            path: None,
                            global,
                            held: info.split_whitespace().any(|word| word.eq_ignore_ascii_case("held")),
                        });
                    }
                }
            }
            apps.sort_by(|a, b| a.global.cmp(&b.global).then_with(|| a.name.cmp(&b.name)));
            Ok(apps)
        }).await
    }

    async fn action(&self, ctx: &ProviderContext, target: &Target, kind: &str, verb: &str) -> Result<Action> {
        let (exe, prefix) = scoop_command(ctx)
            .ok_or_else(|| AiupError::PlatformUnsupported("Scoop is unavailable.".into()))?;
        let (bucket, name) = scoop_spec(target)
            .ok_or_else(|| AiupError::Usage("Expected a Scoop app or bucket/app name".into()))?;
        let spec = if verb == "install" {
            bucket.map_or_else(|| name.to_owned(), |bucket| format!("{bucket}/{name}"))
        } else {
            let apps = self.apps(ctx).await?;
            if let Some(app) = apps.iter().find(|app| app.name.eq_ignore_ascii_case(name)) {
                if app.global {
                    return Ok(empty_action(target, kind, "This is a global Scoop install.", Some("deferred")));
                }
                if app.held && verb == "update" {
                    return Ok(empty_action(target, kind, "This app is held in Scoop.", Some("skipped")));
                }
            }
            name.to_owned()
        };
        let lane = if is_transport_last(&target.id, name) {
            ExecutionLane::TransportLast
        } else {
            ExecutionLane::User(self.name().into())
        };
        let step = scoop_step(&exe, prefix, &[verb, &spec], format!("scoop {verb} {spec}"));
        Ok(single_step_action(target, kind, step, lane))
    }
}

fn scoop_step(exe: &str, mut prefix: Vec<String>, argv: &[&str], label: impl Into<String>) -> Step {
    let uses_powershell = !prefix.is_empty();
    prefix.extend(args(argv));
    let mut step = make_step(exe, prefix, Privilege::None, STEP_TIMEOUT, label);
    if uses_powershell {
        step.env = powershell_env(exe);
    }
    step
}

impl Provider for ScoopProvider {
    fn name(&self) -> &'static str { "scoop" }

    fn is_available<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, bool> {
        Box::pin(async move { scoop_command(ctx).is_some() })
    }

    fn installed<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target)
        -> BoxFuture<'a, Result<Option<Installed>>>
    {
        Box::pin(async move {
            let Some((_, name)) = scoop_spec(target) else { return Ok(None); };
            Ok(self.apps(ctx).await?.iter().find(|app| app.name.eq_ignore_ascii_case(name))
                .map(|app| Installed {
                    version: app.version.clone(), path: app.path.clone(), channel: self.name().into(),
                    ..Installed::default()
                }))
        })
    }

    fn latest<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target)
        -> BoxFuture<'a, Result<Option<Latest>>>
    {
        Box::pin(async move {
            let Some((bucket, name)) = scoop_spec(target) else { return Ok(None); };
            if ctx.platform != PlatformKind::Windows {
                return Ok(None);
            }
            let apps = self.apps(ctx).await?;
            let bucket = bucket.or_else(|| apps.iter().find(|app| app.name.eq_ignore_ascii_case(name))
                .map(|app| app.bucket.as_str()).filter(|bucket| valid_package_token(bucket)))
                .unwrap_or("main");
            let Some(root) = scoop_roots().0 else { return Ok(None); };
            let root = root.join("buckets").join(bucket);
            let file = format!("{name}.json");
            let version = [root.join("bucket").join(&file), root.join(&file)].into_iter()
                .filter_map(|path| fs::read(path).ok())
                .find_map(|data| serde_json::from_slice::<ScoopManifest>(&data).ok())
                .map(|manifest| manifest.version);
            Ok(version.filter(|version| !version.is_empty())
                .map(|version| latest_record(self.name(), &version)))
        })
    }

    fn outdated<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, Result<HashMap<String, String>>> {
        Box::pin(async move {
            let cached = ctx.memo.get_or_try_init("provider:scoop:outdated", || async {
                let Some((exe, prefix)) = scoop_command(ctx) else { return Ok(HashMap::new()); };
                let output = scoop_read(&exe, &prefix, "status").await?;
                let apps = self.apps(ctx).await?;
                let mut outdated = HashMap::new();
                for row in scoop_table(&output.stdout) {
                    if row[2].is_empty() || !version_is_greater(&row[2], &row[1]) {
                        continue;
                    }
                    if row.iter().skip(3).flat_map(|cell| cell.split_whitespace())
                        .any(|word| word.eq_ignore_ascii_case("held"))
                    {
                        continue;
                    }
                    let app = apps.iter().find(|app| app.name.eq_ignore_ascii_case(&row[0]));
                    if app.is_some_and(|app| app.held || app.global) {
                        continue;
                    }
                    let key = match app.filter(|app| valid_package_token(&app.bucket)) {
                        Some(app) => format!("{}/{}", app.bucket, app.name),
                        None => row[0].clone(),
                    };
                    outdated.insert(key, row[2].clone());
                }
                Ok(outdated)
            }).await?;
            Ok((*cached).clone())
        })
    }

    fn extras<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, Result<Vec<PackageRecord>>> {
        Box::pin(async move {
            Ok(self.apps(ctx).await?.iter().map(|app| {
                let mut row = record(self.name(), app.name.clone(), app.version.clone());
                row.path = app.path.clone();
                row
            }).collect())
        })
    }

    fn prefetch<'a>(&'a self, ctx: &'a ProviderContext, _targets: &'a [Target]) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { self.apps(ctx).await.map(|_| ()) })
    }

    fn install<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(async move { self.action(ctx, target, "install", "install").await })
    }

    fn update<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(async move { self.action(ctx, target, "update", "update").await })
    }

    fn remove<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(async move { self.action(ctx, target, "remove", "uninstall").await })
    }

    fn system_upgrade<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, Result<Option<Action>>> {
        Box::pin(async move {
            let Some((exe, prefix)) = scoop_command(ctx) else { return Ok(None); };
            let target = system_target(self.name());
            let mut action = single_step_action(
                &target, "update", scoop_step(&exe, prefix.clone(), &["update"], "scoop update"),
                ExecutionLane::User(self.name().into()),
            );
            action.steps.push(scoop_step(&exe, prefix, &["update", "*"], "scoop update *"));
            Ok(Some(action))
        })
    }
}

struct ChocoProvider;

pub(crate) fn choco_root() -> Option<PathBuf> {
    env_path("ChocolateyInstall").or_else(|| env_path("ProgramData").map(|path| path.join("chocolatey")))
}

fn choco(ctx: &ProviderContext) -> Option<String> {
    if ctx.platform != PlatformKind::Windows {
        return None;
    }
    program(ctx, "choco").or_else(|| {
        let path = choco_root()?.join("bin").join("choco.exe");
        program(ctx, path.to_str()?)
    })
}

fn choco_fields(line: &str) -> Option<(&str, &str, impl Iterator<Item = &str>)> {
    let mut fields = line.split('|').map(str::trim);
    let (id, version) = (fields.next()?, fields.next()?);
    (valid_package_token(id) && !id.contains('+') && !version.is_empty()).then_some((id, version, fields))
}

impl ChocoProvider {
    async fn is_v1(&self, ctx: &ProviderContext, exe: &str) -> Result<bool> {
        let result = ctx.memo.get_or_try_init("provider:choco:v1", || async {
            let version = choco_root().and_then(|root| {
                let source = fs::read_to_string(root.join(r"lib\chocolatey\chocolatey.nuspec")).ok()?;
                Some(source.split_once("<version>")?.1.split_once("</version>")?.0.trim().to_owned())
            });
            let version = match version {
                Some(version) => version,
                None => {
                    let output = run_read(exe, &["--version"], 30, 64 * 1024).await?;
                    read_status(&output, "choco --version", &[0])?;
                    output.stdout.trim().to_owned()
                }
            };
            Ok(matches!(version.split('.').next(), Some("0" | "1")))
        }).await?;
        Ok(*result)
    }

    async fn packages(&self, ctx: &ProviderContext) -> Result<Arc<Vec<PackageRecord>>> {
        ctx.memo.get_or_try_init("provider:choco:list", || async {
            let Some(exe) = choco(ctx) else { return Ok(Vec::new()); };
            let mut argv = vec!["list", "--limit-output"];
            if self.is_v1(ctx, &exe).await? {
                argv.push("--local-only");
            }
            let output = run_read(&exe, &argv, READ_TIMEOUT, MAX_OUTPUT).await?;
            read_status(&output, "choco list", &[0, 2])?;
            Ok(output.stdout.lines().filter_map(|line| {
                let (name, version, _) = choco_fields(line)?;
                Some(record(self.name(), name.into(), version.into()))
            }).collect())
        }).await
    }

    fn action(&self, ctx: &ProviderContext, target: &Target, kind: &str, verb: &str) -> Result<Action> {
        let exe = choco(ctx).ok_or_else(|| AiupError::PlatformUnsupported("Chocolatey is unavailable.".into()))?;
        let id = package_spec(target);
        if !valid_package_token(id) || id.contains('+') {
            return Err(AiupError::Usage("Expected a Chocolatey package ID".into()));
        }
        let mut argv = args(&[verb, id, "-y", "--no-progress"]);
        if verb == "upgrade" && !target.is_system {
            argv.push("--fail-on-not-installed".into());
        }
        let lane = if is_transport_last(&target.id, id) { ExecutionLane::TransportLast } else { ExecutionLane::System };
        let step = make_step(exe, argv, Privilege::Elevated, STEP_TIMEOUT, format!("choco {verb} {id}"));
        Ok(single_step_action(target, kind, step, lane))
    }
}

impl Provider for ChocoProvider {
    fn name(&self) -> &'static str { "choco" }

    fn is_available<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, bool> {
        Box::pin(async move { choco(ctx).is_some() })
    }

    fn installed<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target)
        -> BoxFuture<'a, Result<Option<Installed>>>
    {
        Box::pin(async move {
            Ok(self.packages(ctx).await?.iter()
                .find(|row| row.name.eq_ignore_ascii_case(package_spec(target)))
                .map(installed_record))
        })
    }

    fn latest<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target)
        -> BoxFuture<'a, Result<Option<Latest>>>
    {
        Box::pin(async move {
            let id = package_spec(target).to_ascii_lowercase();
            let updates = self.outdated(ctx).await?;
            if let Some(version) = updates.get(&id) {
                return Ok(Some(latest_record(self.name(), version)));
            }
            Ok(self.installed(ctx, target).await?.filter(|package| !package.version.is_empty())
                .map(|package| latest_record(self.name(), &package.version)))
        })
    }

    fn outdated<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, Result<HashMap<String, String>>> {
        Box::pin(async move {
            let cached = ctx.memo.get_or_try_init("provider:choco:outdated", || async {
                let Some(exe) = choco(ctx) else { return Ok(HashMap::new()); };
                let output = run_read(&exe, &["outdated", "--limit-output"], READ_TIMEOUT, MAX_OUTPUT).await?;
                read_status(&output, "choco outdated", &[0, 2])?;
                Ok(output.stdout.lines().filter_map(|line| {
                    let (id, _, mut fields) = choco_fields(line)?;
                    let available = fields.next()?;
                    let pinned = fields.next().is_some_and(|value| value.eq_ignore_ascii_case("true"));
                    (!available.is_empty() && !pinned).then_some((id.to_ascii_lowercase(), available.into()))
                }).collect())
            }).await?;
            Ok((*cached).clone())
        })
    }

    fn extras<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, Result<Vec<PackageRecord>>> {
        Box::pin(async move { Ok((*self.packages(ctx).await?).clone()) })
    }

    fn prefetch<'a>(&'a self, ctx: &'a ProviderContext, _targets: &'a [Target]) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { self.packages(ctx).await.map(|_| ()) })
    }

    fn install<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(async move { self.action(ctx, target, "install", "install") })
    }

    fn update<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(async move { self.action(ctx, target, "update", "upgrade") })
    }

    fn remove<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(async move { self.action(ctx, target, "remove", "uninstall") })
    }

    fn system_upgrade<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, Result<Option<Action>>> {
        Box::pin(async move {
            let Some(exe) = choco(ctx) else { return Ok(None); };
            let step = make_step(exe, args(&["upgrade", "all", "-y", "--no-progress"]),
                Privilege::Elevated, STEP_TIMEOUT, "choco upgrade all");
            Ok(Some(single_step_action(&system_target(self.name()), "update", step, ExecutionLane::System)))
        })
    }
}

struct AppxProvider;

const APPX_LIST: &str = r#"
Import-Module Appx
$apps=@(Get-AppxPackage | Where-Object {
    !$_.IsFramework -and !$_.IsResourcePackage -and [string]$_.SignatureKind -ne 'System'
} | ForEach-Object {
    [pscustomobject]@{
        name=[string]$_.Name
        version=[string]$_.Version
        full_name=[string]$_.PackageFullName
        family=[string]$_.PackageFamilyName
        location=[string]$_.InstallLocation
    }
})
ConvertTo-Json -InputObject $apps -Compress
"#;

#[derive(Deserialize)]
struct AppxPackage {
    name: String,
    version: String,
    full_name: String,
    family: String,
    location: String,
}

impl AppxProvider {
    async fn packages(&self, ctx: &ProviderContext) -> Result<Arc<Vec<AppxPackage>>> {
        ctx.memo.get_or_try_init("provider:appx:list", || async {
            let Some(exe) = powershell(ctx) else { return Ok(Vec::new()); };
            let output = powershell_read(&exe, APPX_LIST, READ_TIMEOUT).await?;
            read_status(&output, "Get-AppxPackage", &[0])?;
            Ok(serde_json::from_str(output.stdout.trim().trim_start_matches('\u{feff}'))?)
        }).await
    }
}

impl Provider for AppxProvider {
    fn name(&self) -> &'static str { "appx" }

    fn is_available<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, bool> {
        Box::pin(async move { powershell(ctx).is_some() })
    }

    fn installed<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target)
        -> BoxFuture<'a, Result<Option<Installed>>>
    {
        Box::pin(async move {
            let id = package_spec(target);
            let packages = self.packages(ctx).await?;
            let mut best: Option<&AppxPackage> = None;
            for package in packages.iter().filter(|package| {
                [&package.name, &package.full_name, &package.family]
                    .iter().any(|value| value.eq_ignore_ascii_case(id))
            }) {
                if best.is_none_or(|best| version_is_greater(&package.version, &best.version)) {
                    best = Some(package);
                }
            }
            Ok(best.map(|package| Installed {
                version: package.version.clone(),
                path: (!package.location.is_empty()).then(|| PathBuf::from(package.location.as_str())),
                channel: self.name().into(),
                detail: "Managed by Microsoft Store.".into(),
                ..Installed::default()
            }))
        })
    }

    fn extras<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, Result<Vec<PackageRecord>>> {
        Box::pin(async move {
            Ok(self.packages(ctx).await?.iter().map(|package| {
                let mut row = record(self.name(), package.name.clone(), package.version.clone());
                row.path = (!package.location.is_empty()).then(|| PathBuf::from(package.location.as_str()));
                row
            }).collect())
        })
    }

    fn prefetch<'a>(&'a self, ctx: &'a ProviderContext, _targets: &'a [Target]) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { self.packages(ctx).await.map(|_| ()) })
    }

    fn update<'a>(&'a self, _ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(async move {
            Ok(empty_action(target, "update", "Managed by Microsoft Store.", Some("skipped")))
        })
    }
}

struct WindowsUpdateProvider;

const WUA_LIST: &str = r#"
$s=New-Object -ComObject Microsoft.Update.Session
$s.ClientApplicationID='aiup'
$r=$s.CreateUpdateSearcher().Search("IsInstalled=0 and IsHidden=0 and Type='Software'")
if($r.ResultCode -ne 2){throw "WUA search failed: $($r.ResultCode)"}
$titles=@(foreach($update in $r.Updates){[string]$update.Title})
ConvertTo-Json -InputObject $titles -Compress
"#;

// This same function runs in the invoking session and in the one-shot SYSTEM
// task. Keep the script compact for Windows PowerShell's EncodedCommand limit.
// Exit code 10 means no pending software updates.
// Exit code 11 means all updates require input or EULA acceptance.
// Exit code 12 means a pending restart blocked installation.
// Exit code 3010 means installation succeeded and requires a restart.
// Exit code 3011 means at least one update failed and a restart is required.
const WUA_INSTALL: &str = r#"
$ad=-2147024891
$deadline=[DateTime]::UtcNow.AddSeconds(3480)
function Invoke-WuaInstall{
param([string]$Log='',[string]$Ex='',[switch]$Fb,[switch]$Chk)
$ErrorActionPreference='Stop';$ProgressPreference='SilentlyContinue'
$u8=New-Object Text.UTF8Encoding $false;$ad=-2147024891
function L($m){if($Log){[IO.File]::AppendAllText($Log,$m+"`r`n",$u8)}else{[Console]::Out.WriteLine($m)}}
function D($e){for(;$e;$e=$e.InnerException){if($e -is [UnauthorizedAccessException] -or $e.HResult -eq $ad -or $e.Message -match '0x80070005|E_ACCESSDENIED|Access is denied'){return $true}};$false}
$c=1
try{
$s=New-Object -ComObject Microsoft.Update.Session;$s.ClientApplicationID='aiup'
$sr=$s.CreateUpdateSearcher().Search("IsInstalled=0 and IsHidden=0 and Type='Software'")
if($sr.ResultCode -ne 2){throw "WUA search failed: $($sr.ResultCode)"}
$ups=$sr.Updates
if(!$ups.Count){L 'No Windows software updates are waiting.';$c=10}else{
$uc={New-Object -ComObject Microsoft.Update.UpdateColl};$el=& $uc;$dl=& $uc;$sk=@()
foreach($u in $ups){if($u.InstallationBehavior.CanRequestUserInput -or !$u.EulaAccepted){$sk+=$u.Title;continue};[void]$el.Add($u);if(!$u.IsDownloaded){[void]$dl.Add($u)}}
$sm='Skipped update (input/EULA): '
if(!$el.Count){foreach($t in $sk){L ($sm+$t)};$c=11}
elseif($Chk){$c=99}
else{
$in=$s.CreateUpdateInstaller()
foreach($t in $sk){L ($sm+$t)}
$fail=$reb=$blk=$den=$false;$ok=0
$in.AllowSourcePrompts=$false;$in.ForceQuiet=$true
if($in.RebootRequiredBeforeInstallation){$c=12}else{
if($dl.Count){
L "Downloading $($dl.Count) updates."
$dr=$s.CreateUpdateDownloader();$dr.Updates=$dl;$drR=$dr.Download()
if($Fb){
$den=$drR.HResult -eq $ad
for($i=0;!$den -and $i -lt $dl.Count;$i++){$den=$drR.GetUpdateResult($i).HResult -eq $ad}
}
$fail=$drR.ResultCode -ne 2
}
if(!$den){foreach($u in $el){
if(!$u.IsDownloaded){$fail=$true;L "Download failed: $($u.Title)";continue}
if($in.RebootRequiredBeforeInstallation){$blk=$true;$reb=$true;break}
$b=& $uc;[void]$b.Add($u);$in.Updates=$b;L "Installing $($u.Title)"
try{
$r=$in.Install()
if($Fb -and ($r.HResult -eq $ad -or $r.GetUpdateResult(0).HResult -eq $ad)){$den=$true;break}
$reb=$reb -or $r.RebootRequired
if($r.ResultCode -eq 2){$ok++}else{$fail=$true;L "Install result $($r.ResultCode), HRESULT $($r.HResult)."}
}catch{if($Fb -and (D $_.Exception)){$den=$true;break};$fail=$true;L $_.Exception.Message}
}}
if($den){$c=$ad}else{
L "Installed $ok updates."
if($blk){L 'Remaining updates need a restart.'}
if($fail -and $reb){$c=3011}elseif($fail){$c=1}elseif($blk -and !$ok){$c=12}elseif($reb){$c=3010}else{$c=0}
}}}}
}catch{if(($Fb -or $Chk) -and (D $_.Exception)){$c=$ad}else{L $_.Exception.Message;$c=1}}
finally{if($Ex){try{[IO.File]::WriteAllText($Ex,[string]$c,$u8)}catch{}}}
return [int]$c
}
if($env:SSH_CONNECTION -or $env:SSH_CLIENT -or $env:SSH_TTY){
$rc=Invoke-WuaInstall -Chk
if($rc -ne 99 -and $rc -ne $ad){exit $rc}
}else{
$rc=Invoke-WuaInstall -Fb
if($rc -ne $ad){exit $rc}
}
if([DateTime]::UtcNow.AddSeconds(30) -ge $deadline){throw 'Windows Update ran out of time before task fallback'}
$tn='aiup-wua-'+[Guid]::NewGuid().ToString('N')
$wd=Join-Path ([Environment]::GetFolderPath('CommonApplicationData')) $tn
$sp="$wd\run.ps1";$lp="$wd\wua.log";$ep="$wd\exit.txt"
$u8=New-Object Text.UTF8Encoding $false;$reg=$mk=$false;$tc=1;$script:ln=0
function TP($p){Test-Path -LiteralPath $p}
function FL($p){
if(!(TP $p)){return}
$fs=$rd=$null
try{
$fs=New-Object IO.FileStream($p,'Open','Read','ReadWrite');$rd=New-Object IO.StreamReader($fs,$u8)
$i=0;while($null -ne ($l=$rd.ReadLine())){if($i -ge $script:ln){$l;$script:ln++};$i++}
}catch{}finally{if($rd){$rd.Dispose()};if($fs){$fs.Dispose()}}
}
try{
$acl=New-Object Security.AccessControl.DirectorySecurity
$acl.SetSecurityDescriptorSddlForm('D:P(A;OICI;FA;;;S-1-5-18)(A;OICI;FA;;;S-1-5-32-544)')
if(TP $wd){throw 'Work folder already exists'}
[void][IO.Directory]::CreateDirectory($wd,$acl);$mk=$true
$body=${function:Invoke-WuaInstall}.ToString()
$run='param([string]$Log,[string]$Ex)'+"`nfunction Invoke-WuaInstall{`n"+$body+"`n}`n"+'exit (Invoke-WuaInstall -Log $Log -Ex $Ex)'
[IO.File]::WriteAllText($sp,$run,$u8)
$px=Join-Path ([Environment]::SystemDirectory) 'WindowsPowerShell\v1.0\powershell.exe'
$ta="-NoProfile -NonInteractive -ExecutionPolicy Bypass -File `"$sp`" -Log `"$lp`" -Ex `"$ep`""
$act=New-ScheduledTaskAction -Execute $px -Argument $ta
$pr=New-ScheduledTaskPrincipal -UserId 'NT AUTHORITY\SYSTEM' -LogonType ServiceAccount -RunLevel Highest
$cf=New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit (New-TimeSpan -Seconds 3500)
Register-ScheduledTask -TaskName $tn -Action $act -Principal $pr -Settings $cf | Out-Null
$reg=$true
$base=(Get-ScheduledTaskInfo $tn).LastRunTime
Start-ScheduledTask $tn
$t0=[DateTime]::UtcNow.AddSeconds(30);$st=$to=$false
while($true){
FL $lp
$tk=Get-ScheduledTask $tn;$ti=Get-ScheduledTaskInfo $tn;$rn=$tk.State -eq 'Running'
if($rn -or (TP $ep) -or $ti.LastRunTime -gt $base){$st=$true}
if($st -and !$rn -and $tk.State -ne 'Queued'){break}
$w=[DateTime]::UtcNow
if(!$st -and $w -gt $t0){$to=$true;'WUA task did not start.';break}
if($w -gt $deadline){$to=$true;'WUA task timed out.';break}
Start-Sleep 1
}
FL $lp
if($to){$tc=1}elseif(TP $ep){
$rw=([IO.File]::ReadAllText($ep,$u8)).Trim();$pv=0
if([int]::TryParse($rw,[ref]$pv)){$tc=$pv}else{'Invalid Windows Update task exit code.';$tc=1}
}else{
$lr=[uint32](Get-ScheduledTaskInfo $tn).LastTaskResult
('WUA task exited without an exit file (0x{0:X8}).' -f $lr)
if($lr -in 10,11,12,3010,3011){$tc=[int]$lr}
}
}finally{
if($reg){
try{
if((Get-ScheduledTask $tn).State -in 'Running','Queued'){Stop-ScheduledTask $tn;Start-Sleep -Milliseconds 500}
}catch{Write-Warning "Could not stop the Windows Update task: $($_.Exception.Message)";$tc=1}
try{Unregister-ScheduledTask $tn -Confirm:$false}catch{Write-Warning "Could not remove the Windows Update task: $($_.Exception.Message)";$tc=1}
}
if($mk){try{Remove-Item -LiteralPath $wd -Recurse -Force}catch{Write-Warning "Could not remove the Windows Update work folder: $($_.Exception.Message)";$tc=1}}
}
exit $tc
"#;

const WUA_REBOOT: &str = r#"
$known=$true
try{
$info=New-Object -ComObject Microsoft.Update.SystemInfo
$reboot=[bool]$info.RebootRequired
}catch{$known=$false;$reboot=$false}
if(!$reboot){
$reboot=(Test-Path -LiteralPath 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\WindowsUpdate\Auto Update\RebootRequired') -or
        (Test-Path -LiteralPath 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Component Based Servicing\RebootPending')
}
if($reboot -or $known){ConvertTo-Json -InputObject $reboot -Compress}else{'null'}
"#;

impl Provider for WindowsUpdateProvider {
    fn name(&self) -> &'static str { "windows-update" }

    fn is_available<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, bool> {
        Box::pin(async move { powershell(ctx).is_some() })
    }

    fn installed<'a>(&'a self, _ctx: &'a ProviderContext, _target: &'a Target)
        -> BoxFuture<'a, Result<Option<Installed>>>
    {
        Box::pin(async { Ok(None) })
    }

    fn outdated<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, Result<HashMap<String, String>>> {
        Box::pin(async move {
            let cached = ctx.memo.get_or_try_init("provider:windows-update:outdated", || async {
                let Some(exe) = powershell(ctx) else { return Ok(HashMap::new()); };
                let output = powershell_read(&exe, WUA_LIST, READ_TIMEOUT).await?;
                read_status(&output, "Windows Update search", &[0])?;
                let titles: Vec<String> = serde_json::from_str(output.stdout.trim().trim_start_matches('\u{feff}'))?;
                Ok(titles.into_iter().filter(|title| !title.is_empty())
                    .map(|title| (title, String::new())).collect())
            }).await?;
            Ok((*cached).clone())
        })
    }

    fn system_upgrade<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, Result<Option<Action>>> {
        Box::pin(async move {
            let Some(exe) = powershell(ctx) else { return Ok(None); };
            if self.outdated(ctx).await.is_ok_and(|updates| updates.is_empty()) {
                return Ok(None);
            }
            let target = system_target(self.name());
            if !platform::is_elevated() {
                return Ok(Some(empty_action(
                    &target, "update", "Run from an elevated terminal.", Some("deferred"),
                )));
            }
            let mut step = make_step(
                exe.as_str(), powershell_args(WUA_INSTALL), Privilege::Elevated, STEP_TIMEOUT,
                "Install Windows software updates",
            );
            step.env = powershell_env(&exe);
            Ok(Some(single_step_action(&target, "update", step, ExecutionLane::System)))
        })
    }

    fn reboot_status<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, Result<Option<RebootStatus>>> {
        Box::pin(async move {
            let Some(exe) = powershell(ctx) else { return Ok(None); };
            let output = powershell_read(&exe, WUA_REBOOT, 30).await?;
            read_status(&output, "Windows Update reboot status", &[0])?;
            let needed: Option<bool> = serde_json::from_str(output.stdout.trim().trim_start_matches('\u{feff}'))?;
            Ok(needed.map(|needed| RebootStatus {
                needed,
                reason: if needed { "Windows Update requires a restart.".into() } else { String::new() },
                services: Vec::new(),
            }))
        })
    }
}
