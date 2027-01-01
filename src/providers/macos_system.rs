//! App Store updates, Apple software updates and the Screenpipe DMG updater.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::Deserialize;
use walkdir::{DirEntry, WalkDir};

use super::{BoxFuture, Provider, ProviderContext, empty_action, make_step, single_step_action};
use crate::error::{AiupError, Result};
use crate::model::{
    Action, ExecutionLane, Installed, Latest, PackageRecord, PlatformKind, Privilege, RebootStatus,
    Target,
};
use crate::platform::{
    self,
    plist::{AppBundleInfo, read_app_info},
    proc::{RunOptions, RunOutput, run_command, run_read},
};
use crate::redact::sanitize_terminal_text;
use crate::versions::version_cmp;

const SOFTWAREUPDATE: &str = "/usr/sbin/softwareupdate";
const SOFTWAREUPDATE_PLANNED_RESTART_KEY: &str = "softwareupdate:planned_restart";
const SOFTWAREUPDATE_UNEXECUTED_KEY: &str = "provider:softwareupdate:planned_unexecuted";
const SCREENPIPE_APP: &str = "/Applications/screenpipe.app";
const SCREENPIPE_ID: &str = "screenpi.pe";
const SYSTEM_LIST_LIMIT: usize = 1024 * 1024;
// Bounds a stalled background install, which would otherwise hold up the rest of the run.
const SOFTWAREUPDATE_IDLE_TIMEOUT: u64 = 1800;

struct MasProvider;
struct SoftwareUpdateProvider;
struct ScreenpipeDmgProvider;

pub fn providers() -> Vec<Arc<dyn Provider>> {
    vec![Arc::new(MasProvider), Arc::new(SoftwareUpdateProvider), Arc::new(ScreenpipeDmgProvider)]
}

fn on_macos(ctx: &ProviderContext) -> bool {
    cfg!(target_os = "macos") && ctx.platform == PlatformKind::MacOs
}

fn require_success(command: &str, output: RunOutput) -> Result<RunOutput> {
    if output.timed_out {
        return Err(AiupError::Timeout(format!("{command} timed out.")));
    }
    if output.exit_code != 0 {
        return Err(AiupError::Other(format!("{command} exited with status {}.", output.exit_code)));
    }
    Ok(output)
}

fn system_target(channel: &str, label: &str) -> Target {
    Target {
        id: channel.into(),
        channel: channel.into(),
        label: label.into(),
        is_system: true,
        ..Target::default()
    }
}

fn system_action(target: &Target, step: crate::model::Step) -> Action {
    let mut action = single_step_action(target, "update", step, ExecutionLane::System);
    action.system_covered = true;
    action
}

#[derive(Clone)]
struct MasRow {
    id: String,
    name: String,
    version: String,
    offered: Option<String>,
}

fn parse_mas_rows(output: &str, outdated: bool) -> Vec<MasRow> {
    sanitize_terminal_text(output).lines().filter_map(|line| {
        let line = line.trim();
        let split = line.find(char::is_whitespace)?;
        let (id, name_version) = line.split_at(split);
        if id.is_empty() || id.len() > 15 || !id.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let (name, versions) = name_version.trim().strip_suffix(')')?.rsplit_once(" (")?;
        let (version, offered) = if outdated {
            let (old, new) = versions.split_once("->").or_else(|| versions.split_once('→'))?;
            let new = new.trim();
            if new.is_empty() {
                return None;
            }
            (old.trim(), Some(new.to_owned()))
        } else {
            (versions.trim(), None)
        };
        if name.is_empty() || version.is_empty() {
            return None;
        }
        Some(MasRow { id: id.to_owned(), name: name.to_owned(), version: version.to_owned(), offered })
    }).collect()
}

async fn mas_rows(ctx: &ProviderContext, outdated: bool) -> Result<Arc<Vec<MasRow>>> {
    let (query, key) = if outdated {
        ("outdated", "provider:mas:outdated")
    } else {
        ("list", "provider:mas:list")
    };
    ctx.memo.get_or_try_init(key, || async {
        let output = run_read("mas", &[query], 60, SYSTEM_LIST_LIMIT).await?;
        let output = require_success("mas", output)?;
        Ok(parse_mas_rows(&output.stdout, outdated))
    }).await
}

fn mas_id(target: &Target) -> Option<&str> {
    let spec = if target.spec.is_empty() { &target.id } else { &target.spec };
    let id = spec.strip_prefix("mas:").unwrap_or(spec);
    (!id.is_empty() && id.len() <= 15 && id.bytes().all(|byte| byte.is_ascii_digit())).then_some(id)
}

fn has_mas_receipt(path: &Path) -> bool {
    path.join("Contents/_MASReceipt/receipt").is_file()
}

fn mas_app_version(path: &Path) -> Option<String> {
    if !has_mas_receipt(path) {
        return None;
    }
    read_app_info(path).ok()?.best_version().map(str::to_owned)
}

fn app_directory(entry: &DirEntry) -> bool {
    entry.file_type().is_dir()
        && entry.path().extension().and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
}

fn app_name_matches(value: Option<&str>, name: &str) -> bool {
    value.is_some_and(|value| {
        value.strip_suffix(".app").unwrap_or(value).trim().eq_ignore_ascii_case(name.trim())
    })
}

#[derive(Clone)]
struct MasAppBundle {
    path: PathBuf,
    version: String,
    file_stem: Option<String>,
    display_name: Option<String>,
    name: Option<String>,
    bundle_id: Option<String>,
}

fn scan_mas_app_bundles() -> Vec<MasAppBundle> {
    let mut roots = vec![PathBuf::from("/Applications")];
    if let Ok(home) = crate::paths::home_dir() {
        roots.push(home.join("Applications"));
    }
    let mut bundles = Vec::new();
    for root in roots {
        for entry in WalkDir::new(root).min_depth(1).max_depth(3).into_iter().filter_map(|entry| entry.ok()) {
            if !app_directory(&entry) {
                continue;
            }
            let path = entry.path();
            if path.ancestors().skip(1).any(|parent| {
                parent.extension().and_then(|ext| ext.to_str()).is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
            }) || !has_mas_receipt(path) {
                continue;
            }
            let Ok(info) = read_app_info(path) else { continue };
            let Some(version) = info.best_version().map(str::to_owned) else { continue };
            bundles.push(MasAppBundle {
                path: path.to_path_buf(),
                version,
                file_stem: path.file_stem().and_then(|stem| stem.to_str()).map(str::to_owned),
                display_name: info.display_name,
                name: info.name,
                bundle_id: info.bundle_id,
            });
        }
    }
    bundles
}

async fn mas_app_bundles(ctx: &ProviderContext) -> Result<Arc<Vec<MasAppBundle>>> {
    ctx.memo.get_or_try_init("provider:mas:app_bundles", || async {
        tokio::task::spawn_blocking(scan_mas_app_bundles)
            .await
            .map_err(|err| AiupError::Other(format!("Could not scan App Store bundles: {err}")))
    }).await
}

fn find_mas_app(bundles: &[MasAppBundle], name: &str) -> Option<(PathBuf, String)> {
    if name.trim().is_empty() {
        return None;
    }
    let mut found = None;
    for bundle in bundles {
        if app_name_matches(bundle.file_stem.as_deref(), name)
            || app_name_matches(bundle.display_name.as_deref(), name)
            || app_name_matches(bundle.name.as_deref(), name)
            || app_name_matches(bundle.bundle_id.as_deref(), name)
        {
            if found.is_some() {
                return None;
            }
            found = Some((bundle.path.clone(), bundle.version.clone()));
        }
    }
    found
}

fn mas_installed(version: String, path: Option<PathBuf>, detail: &str) -> Installed {
    Installed { version, path, channel: "mas".into(), detail: detail.into(), ..Installed::default() }
}

async fn resolve_mas_install(
    ctx: &ProviderContext,
    id: &str,
    known_name: &str,
) -> Result<Option<Installed>> {
    // The engine invalidates mas list after a write. Keep the resolved identity
    // across that invalidation and reread its plist at the same path.
    let path_key = format!("mas:app_path:{id}");
    if let Some(path) = ctx.memo.get::<PathBuf>(&path_key).await {
        if let Some(version) = mas_app_version(&path) {
            return Ok(Some(mas_installed(version, Some(path.as_ref().clone()), "App bundle")));
        }
        ctx.memo.invalidate(&path_key).await;
    }

    let (rows_res, bundles_res) = tokio::join!(mas_rows(ctx, false), mas_app_bundles(ctx));
    let bundles = bundles_res.ok();
    match rows_res {
        Ok(rows) => {
            let Some(row) = rows.iter().find(|row| row.id == id) else {
                return Ok(None);
            };
            let bundle = bundles.as_deref().and_then(|bundles| {
                find_mas_app(bundles, &row.name).or_else(|| {
                    if row.name != known_name {
                        find_mas_app(bundles, known_name)
                    } else {
                        None
                    }
                })
            });
            if let Some((path, version)) = bundle {
                ctx.memo.insert(path_key, path.clone()).await;
                return Ok(Some(mas_installed(version, Some(path), "App bundle")));
            }
            Ok(Some(mas_installed(row.version.clone(), None, "mas list")))
        }
        Err(err) => {
            if let Some(bundles) = bundles.as_deref() {
                if let Some((path, version)) = find_mas_app(bundles, known_name) {
                    ctx.memo.insert(path_key, path.clone()).await;
                    return Ok(Some(mas_installed(version, Some(path), "App bundle")));
                }
            }
            Err(err)
        }
    }
}

impl Provider for MasProvider {
    fn name(&self) -> &'static str {
        "mas"
    }

    fn is_available<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, bool> {
        Box::pin(async move { on_macos(ctx) && platform::which("mas").is_some() })
    }

    fn installed<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Option<Installed>>> {
        Box::pin(async move {
            let Some(id) = mas_id(target) else { return Ok(None) };
            resolve_mas_install(ctx, id, &target.label).await
        })
    }

    fn latest<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Option<Latest>>> {
        Box::pin(async move {
            let Some(id) = mas_id(target) else { return Ok(None) };
            let rows = mas_rows(ctx, true).await?;
            if let Some(version) = rows.iter().find(|row| row.id == id).and_then(|row| row.offered.clone()) {
                return Ok(Some(available_version(version, "mas outdated")));
            }
            Ok(self.installed(ctx, target).await?.filter(|app| !app.version.is_empty())
                .map(|app| available_version(app.version, "mas outdated")))
        })
    }

    fn outdated<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, Result<HashMap<String, String>>> {
        Box::pin(async move {
            let rows = mas_rows(ctx, true).await?;
            Ok(rows.iter().filter_map(|row| Some((row.id.clone(), row.offered.clone()?))).collect())
        })
    }

    fn extras<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, Result<Vec<PackageRecord>>> {
        Box::pin(async move {
            let rows = mas_rows(ctx, false).await?;
            Ok(rows.iter().map(|row| PackageRecord {
                manager: self.name().into(),
                name: row.id.clone(),
                version: row.version.clone(),
                explicit: true,
                description: row.name.clone(),
                ..PackageRecord::default()
            }).collect())
        })
    }

    fn update<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(async move {
            let id = mas_id(target).ok_or_else(|| AiupError::Usage("Invalid App Store app ID.".into()))?;
            if ctx.no_sudo && !platform::is_root() {
                let mut action = empty_action(
                    target,
                    "update",
                    "App Store updates require administrator access.",
                    Some("deferred"),
                );
                action.lane = ExecutionLane::User("mas".into());
                return Ok(action);
            }
            let reported_name = mas_rows(ctx, true).await.ok()
                .and_then(|rows| rows.iter().find(|row| row.id == id).map(|row| row.name.clone()));
            let _ = resolve_mas_install(ctx, id, reported_name.as_deref().unwrap_or(&target.label)).await?;
            let mut step = make_step("mas", vec!["upgrade".into(), id.into()], Privilege::HelperSudo, 1800, "Update App Store app");
            step.needs_tty = ctx.interactive;
            Ok(single_step_action(target, "update", step, ExecutionLane::User("mas".into())))
        })
    }

    fn system_upgrade<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, Result<Option<Action>>> {
        Box::pin(async move {
            let rows = mas_rows(ctx, true).await?;
            if rows.is_empty() {
                return Ok(None);
            }
            let target = system_target("mas", "App Store updates");
            if ctx.no_sudo && !platform::is_root() {
                let mut action = empty_action(
                    &target,
                    "update",
                    "App Store updates require administrator access.",
                    Some("deferred"),
                );
                action.lane = ExecutionLane::System;
                return Ok(Some(action));
            }
            if let Ok(bundles) = mas_app_bundles(ctx).await {
                for row in rows.iter() {
                    if let Some((path, _)) = find_mas_app(&bundles, &row.name) {
                        ctx.memo.insert(format!("mas:app_path:{}", row.id), path).await;
                    }
                }
            }
            let mut step = make_step("mas", vec!["upgrade".into()], Privilege::HelperSudo, 3600, "Update App Store apps");
            step.needs_tty = ctx.interactive;
            Ok(Some(system_action(&target, step)))
        })
    }
}

#[derive(Default)]
struct AppleUpdate {
    label: String,
    title: String,
    version: String,
    restart: bool,
}

impl AppleUpdate {
    fn is_os(&self) -> bool {
        [&self.label, &self.title].iter().any(|name| {
            let name = name.to_ascii_lowercase();
            let name = name.strip_prefix("upgrade to ").or_else(|| name.strip_prefix("install "))
                .unwrap_or(&name);
            name == "macos" || name.starts_with("macos ") || name.starts_with("macos-")
                || name == "os x" || name.starts_with("os x ") || name.starts_with("os x-")
        })
    }

    fn can_install(&self, current_version: Option<&str>) -> bool {
        if !self.is_os() {
            return true;
        }
        current_version.and_then(os_major).is_some_and(|current| os_major(&self.version) == Some(current))
    }

    fn matches(&self, spec: &str) -> bool {
        self.label == spec || self.label == spec.strip_prefix("sw:").unwrap_or_default()
            || apple_update_id(&self.label) == spec
    }
}

fn os_major(version: &str) -> Option<(u32, u32)> {
    let mut parts = version.trim().split('.');
    let major = parts.next()?.parse().ok()?;
    // On pre-Big Sur macOS, the second number identifies the OS release.
    let minor = if major == 10 { parts.next()?.parse().ok()? } else { 0 };
    Some((major, minor))
}

fn apple_update_id(label: &str) -> String {
    use std::fmt::Write;
    let mut id = "sw:".to_owned();
    for byte in label.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            id.push(char::from(byte));
        } else {
            let _ = write!(&mut id, "%{byte:02X}");
        }
    }
    id
}

fn parse_apple_updates(output: &str) -> Result<Vec<AppleUpdate>> {
    let mut rows = Vec::<AppleUpdate>::new();
    let mut no_updates = false;
    for line in output.lines().map(str::trim) {
        if line.trim_end_matches('.').eq_ignore_ascii_case("No new software available") {
            no_updates = true;
        }

        let lower = line.to_ascii_lowercase();
        let restart = lower.contains("[restart]")
            || lower.split(',').map(str::trim).any(|field| field == "action: restart");
        if let Some(label) = line.strip_prefix("* Label:").or_else(|| line.strip_prefix("- Label:")) {
            let label = label.trim();
            if label.is_empty() || label.starts_with('-') {
                return Err(AiupError::Other("An Apple software update has an invalid label.".into()));
            }
            rows.push(AppleUpdate { label: label.to_owned(), restart, ..AppleUpdate::default() });
        } else if let Some(row) = rows.last_mut() {
            if let Some(title) = line.strip_prefix("Title:") {
                row.title = title.split_once(", Version:").map_or(title, |(title, _)| title).trim().to_owned();
            }
            if let Some((_, tail)) = line.split_once(", Version:").or_else(|| line.strip_prefix("Version:").map(|tail| ("", tail))) {
                row.version = tail.split([',', '[']).next().unwrap_or_default().trim().to_owned();
            }
            row.restart |= restart;
        }
    }
    if (rows.is_empty() && !no_updates) || rows.iter().any(|row| row.version.is_empty()) {
        return Err(AiupError::Other("Could not parse the Apple software update list.".into()));
    }
    Ok(rows)
}

async fn apple_updates(ctx: &ProviderContext) -> Result<Arc<Vec<AppleUpdate>>> {
    ctx.memo.get_or_try_init("provider:softwareupdate:list", || async {
        let args = vec!["--list".into()];
        let options = RunOptions {
            env: vec![("LC_ALL".into(), "C".into())],
            timeout_secs: 120,
            max_bytes: SYSTEM_LIST_LIMIT,
            detach_tty: true,
            detect_prompts: false,
            ..RunOptions::default()
        };
        let output = run_command(SOFTWAREUPDATE, &args, &options, None).await?;
        let output = require_success("softwareupdate --list", output)?;
        parse_apple_updates(&output.combined)
    }).await
}

async fn macos_version(ctx: &ProviderContext) -> Option<Arc<String>> {
    ctx.memo.get_or_try_init("softwareupdate:macos_version", || async {
        let output = run_read("/usr/bin/sw_vers", &["-productVersion"], 10, 4096).await?;
        let version = require_success("sw_vers", output)?.stdout.trim().to_owned();
        if os_major(&version).is_none() {
            return Err(AiupError::Other("Could not determine the installed macOS major version.".into()));
        }
        Ok(version)
    }).await.ok()
}

fn apple_action(ctx: &ProviderContext, target: &Target, labels: impl IntoIterator<Item = String>) -> Action {
    if ctx.no_sudo && !platform::is_root() {
        let mut action = empty_action(target, "update", "Apple software updates require administrator access.", Some("deferred"));
        action.lane = ExecutionLane::System;
        return action;
    }
    let mut args = vec!["--install".into()];
    args.extend(labels);
    let mut step = make_step(SOFTWAREUPDATE, args, Privilege::Sudo, 7200, "Install Apple software updates");
    step.needs_tty = ctx.interactive;
    if !ctx.interactive {
        step.idle_timeout_secs = Some(SOFTWAREUPDATE_IDLE_TIMEOUT);
    }
    system_action(target, step)
}

/// On Apple silicon, softwareupdate can ask for a Mac owner's password on the
/// terminal before it installs macOS, even under sudo. Without an attached
/// terminal nobody sees that prompt and the step waits until it times out.
fn needs_owner_password(ctx: &ProviderContext, row: &AppleUpdate) -> bool {
    cfg!(all(target_os = "macos", target_arch = "aarch64")) && !ctx.interactive && row.is_os()
}

fn owner_password_note(version: &str) -> String {
    format!("macOS {version} needs your Mac password. Install it in System Settings > General > Software Update, or run aiup system in a terminal.")
}

fn available_version(version: String, source: &str) -> Latest {
    Latest { version, source: source.into(), checked: true, ..Latest::default() }
}

async fn planned_restart_set(ctx: &ProviderContext) -> Result<Arc<Mutex<BTreeSet<String>>>> {
    ctx.memo
        .get_or_try_init(SOFTWAREUPDATE_PLANNED_RESTART_KEY, || async {
            Ok(Mutex::new(BTreeSet::new()))
        })
        .await
}

async fn add_planned_restart(ctx: &ProviderContext, label: String) -> Result<()> {
    let planned = planned_restart_set(ctx).await?;
    {
        let mut labels = planned.lock().unwrap_or_else(|err| err.into_inner());
        labels.insert(label);
    }
    ctx.memo.insert(SOFTWAREUPDATE_UNEXECUTED_KEY, true).await;
    Ok(())
}

async fn clear_planned_restart(ctx: &ProviderContext) {
    if let Some(planned) = ctx.memo.get::<Mutex<BTreeSet<String>>>(SOFTWAREUPDATE_PLANNED_RESTART_KEY).await {
        let mut labels = planned.lock().unwrap_or_else(|err| err.into_inner());
        labels.clear();
    }
    ctx.memo.invalidate(SOFTWAREUPDATE_UNEXECUTED_KEY).await;
}

async fn replace_planned_restart(ctx: &ProviderContext, labels: Vec<String>) -> Result<()> {
    if labels.is_empty() {
        clear_planned_restart(ctx).await;
        return Ok(());
    }
    let planned = planned_restart_set(ctx).await?;
    {
        let mut set = planned.lock().unwrap_or_else(|err| err.into_inner());
        set.clear();
        set.extend(labels);
    }
    ctx.memo.insert(SOFTWAREUPDATE_UNEXECUTED_KEY, true).await;
    Ok(())
}

impl Provider for SoftwareUpdateProvider {
    fn name(&self) -> &'static str {
        "softwareupdate"
    }

    fn is_available<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, bool> {
        Box::pin(async move { on_macos(ctx) && platform::which(SOFTWAREUPDATE).is_some() })
    }

    fn installed<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Option<Installed>>> {
        Box::pin(async move {
            if !target.is_system && target.id != self.name() {
                return Ok(None);
            }
            Ok(macos_version(ctx).await.map(|version| Installed {
                version: version.as_ref().clone(),
                channel: self.name().into(),
                ..Installed::default()
            }))
        })
    }

    fn latest<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Option<Latest>>> {
        Box::pin(async move {
            let spec = if target.spec.is_empty() { &target.id } else { &target.spec };
            let updates = apple_updates(ctx).await?;
            Ok(updates.iter().find(|row| row.matches(spec))
                .map(|row| available_version(row.version.clone(), "softwareupdate --list")))
        })
    }

    fn outdated<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, Result<HashMap<String, String>>> {
        Box::pin(async move {
            let updates = apple_updates(ctx).await?;
            Ok(updates.iter().map(|row| (row.label.clone(), row.version.clone())).collect())
        })
    }

    fn update<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(async move {
            let spec = if target.spec.is_empty() { &target.id } else { &target.spec };
            let updates = apple_updates(ctx).await?;
            let Some(row) = updates.iter().find(|row| row.matches(spec)) else {
                return Ok(empty_action(target, "update", "This Apple software update is no longer listed.", Some("skipped")));
            };
            let current = macos_version(ctx).await;
            if !row.can_install(current.as_deref().map(String::as_str)) {
                return Ok(empty_action(target, "update", "Review this macOS upgrade in System Settings.", Some("skipped")));
            }
            if needs_owner_password(ctx, row) {
                return Ok(empty_action(target, "update", owner_password_note(&row.version), Some("deferred")));
            }
            let action = apple_action(ctx, target, [row.label.clone()]);
            if !action.steps.is_empty() && row.restart {
                add_planned_restart(ctx, row.label.clone()).await?;
            }
            Ok(action)
        })
    }

    fn system_upgrade<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, Result<Option<Action>>> {
        Box::pin(async move {
            let updates = apple_updates(ctx).await?;
            if updates.is_empty() {
                clear_planned_restart(ctx).await;
                return Ok(None);
            }
            let current = macos_version(ctx).await;
            let (left, installable): (Vec<&AppleUpdate>, Vec<&AppleUpdate>) = updates.iter()
                .filter(|row| row.can_install(current.as_deref().map(String::as_str)))
                .partition(|row| needs_owner_password(ctx, row));
            let left_note = left.first().map(|row| owner_password_note(&row.version));
            let target = system_target("softwareupdate", "Apple software updates");
            if installable.is_empty() {
                clear_planned_restart(ctx).await;
                return Ok(left_note.map(|note| {
                    let mut action = empty_action(&target, "update", note, Some("deferred"));
                    action.lane = ExecutionLane::System;
                    action
                }));
            }
            let mut action = apple_action(ctx, &target, installable.iter().map(|row| row.label.clone()));
            let restart_labels: Vec<String> = if action.steps.is_empty() {
                Vec::new()
            } else {
                installable.iter().filter(|row| row.restart).map(|row| row.label.clone()).collect()
            };
            replace_planned_restart(ctx, restart_labels).await?;
            if let Some(note) = left_note.filter(|_| !action.steps.is_empty()) {
                // The other updates still run; the row ends deferred so macOS stays visible.
                action.result = "deferred".into();
                action.note = note;
            }
            Ok(Some(action))
        })
    }

    fn reboot_status<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, Result<Option<RebootStatus>>> {
        Box::pin(async move {
            let Some(planned_restart) = ctx.memo.get::<Mutex<BTreeSet<String>>>(SOFTWAREUPDATE_PLANNED_RESTART_KEY).await else {
                return Ok(None);
            };
            if ctx.memo.get::<bool>(SOFTWAREUPDATE_UNEXECUTED_KEY).await.is_some() {
                return Ok(None);
            }
            let planned_labels: Vec<String> = {
                let labels = planned_restart.lock().unwrap_or_else(|err| err.into_inner());
                if labels.is_empty() {
                    return Ok(None);
                }
                labels.iter().cloned().collect()
            };
            let remaining = apple_updates(ctx).await?;
            let installed_restart = planned_labels.iter()
                .any(|label| !remaining.iter().any(|row| row.label == *label));
            Ok(installed_restart.then(|| RebootStatus {
                needed: true,
                reason: "Reboot needed to finish macOS updates.".into(),
                services: Vec::new(),
            }))
        })
    }
}

#[derive(Deserialize)]
struct ScreenpipeManifest {
    version: String,
}

fn screenpipe_arch() -> Option<(&'static str, &'static str)> {
    match std::env::consts::ARCH {
        "aarch64" => Some(("aarch64", "macos-arm")),
        "x86_64" => Some(("x86_64", "macos-intel")),
        _ => None,
    }
}

fn screenpipe_bundle() -> Result<Option<AppBundleInfo>> {
    let app = Path::new(SCREENPIPE_APP);
    match app.symlink_metadata() {
        Ok(metadata) if metadata.file_type().is_dir() => {}
        Ok(_) => return Err(AiupError::Other("The Screenpipe app path is not a regular app directory.".into())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    }
    let info = read_app_info(app)?;
    if info.bundle_id.as_deref() != Some(SCREENPIPE_ID)
        || !info.best_version().is_some_and(screenpipe_version)
    {
        return Err(AiupError::Other("Could not verify the installed Screenpipe bundle identity and version.".into()));
    }
    Ok(Some(info))
}

fn screenpipe_version(version: &str) -> bool {
    version.len() <= 128
        && version.strip_prefix('v').unwrap_or(version).as_bytes().first().is_some_and(u8::is_ascii_digit)
        && version.bytes().all(|byte| byte.is_ascii_alphanumeric() || b".-+_".contains(&byte))
}

async fn screenpipe_manifest(ctx: &ProviderContext, arch: &str, version: &str) -> Result<Arc<Option<ScreenpipeManifest>>> {
    let key = format!("provider:screenpipe-dmg:stable:{arch}:{version}");
    ctx.memo.get_or_try_init(&key, || async {
        let endpoint = format!("https://screenpipe.com/api/app-update/stable/darwin-{arch}/{version}");
        let bytes = ctx.net.get_bytes_cached(&endpoint, ctx.net.default_timeout_secs(), 64 * 1024).await?;
        if bytes.is_empty() {
            return Ok(None);
        }
        let metadata: ScreenpipeManifest = serde_json::from_slice(&bytes)?;
        if !screenpipe_version(&metadata.version) {
            return Err(AiupError::Other("The Screenpipe update manifest has an invalid version.".into()));
        }
        Ok(Some(metadata))
    }).await
}

#[cfg(target_os = "macos")]
fn screenpipe_privilege(installed: bool) -> Privilege {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: the path is a fixed NUL-terminated literal.
    let writable = unsafe { libc::access(c"/Applications".as_ptr(), libc::W_OK | libc::X_OK) } == 0;
    // SAFETY: geteuid has no arguments and cannot fail.
    let uid = unsafe { libc::geteuid() };
    let app_owned = !installed || Path::new(SCREENPIPE_APP).metadata().is_ok_and(|meta| meta.uid() == uid);
    if writable && app_owned { Privilege::None } else { Privilege::Sudo }
}

#[cfg(not(target_os = "macos"))]
fn screenpipe_privilege(_installed: bool) -> Privilege {
    Privilege::None
}

impl ScreenpipeDmgProvider {
    async fn action(&self, ctx: &ProviderContext, target: &Target, kind: &str) -> Result<Action> {
        if !on_macos(ctx) {
            return Err(AiupError::PlatformUnsupported("Screenpipe DMG updates require macOS.".into()));
        }
        let (arch, download_platform) = screenpipe_arch().ok_or_else(|| {
            AiupError::PlatformUnsupported("Screenpipe has no DMG for this architecture.".into())
        })?;
        let bundle = screenpipe_bundle()?;
        let current = bundle.as_ref().and_then(AppBundleInfo::best_version);
        if current.is_some() {
            let screenpipe = PathBuf::from(SCREENPIPE_APP);
            let canonical = screenpipe.canonicalize().unwrap_or(screenpipe);
            let running = super::macos_brew::running_app_paths_cached(ctx).await;
            if running.iter().any(|path| {
                path == &canonical || path.to_string_lossy().eq_ignore_ascii_case(SCREENPIPE_APP)
            }) {
                return Ok(empty_action(target, kind, "Close Screenpipe and run aiup again.", Some("deferred")));
            }
        }

        let privilege = screenpipe_privilege(current.is_some());
        if privilege == Privilege::Sudo && ctx.no_sudo && !platform::is_root() {
            return Ok(empty_action(target, kind, "Replacing Screenpipe requires administrator access.", Some("deferred")));
        }

        let manifest = screenpipe_manifest(ctx, arch, current.unwrap_or("0.0.0")).await?;
        let Some(manifest) = manifest.as_ref() else {
            if current.is_some() {
                return Ok(empty_action(target, kind, "Screenpipe is already current.", Some("unchanged")));
            }
            return Err(AiupError::Other("Screenpipe did not advertise a verified installation version.".into()));
        };
        if let Some(current) = current {
            match version_cmp(&manifest.version, current) {
                std::cmp::Ordering::Less => return Err(AiupError::Other("Screenpipe metadata would downgrade the installed app.".into())),
                std::cmp::Ordering::Equal => return Ok(empty_action(target, kind, "Screenpipe is already current.", Some("unchanged"))),
                std::cmp::Ordering::Greater => {}
            }
        }

        // The Tauri manifest verifies the expected release version. Fetch the
        // matching architecture from the fixed official DMG endpoint.
        let url = format!("https://screenpipe.com/api/download?platform={download_platform}&channel=stable");
        let step = make_step("/bin/sh", vec![
            "-c".into(), SCREENPIPE_HELPER.into(), "screenpipe-dmg".into(),
            url, current.unwrap_or_default().into(), manifest.version.clone(),
        ], privilege, 1800, "Download, verify and replace the Screenpipe app");
        Ok(single_step_action(target, kind, step, ExecutionLane::User("screenpipe-dmg".into())))
    }
}

impl Provider for ScreenpipeDmgProvider {
    fn name(&self) -> &'static str {
        "screenpipe-dmg"
    }

    fn is_available<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, bool> {
        Box::pin(async move { on_macos(ctx) && screenpipe_arch().is_some() })
    }

    fn installed<'a>(&'a self, _ctx: &'a ProviderContext, _target: &'a Target) -> BoxFuture<'a, Result<Option<Installed>>> {
        Box::pin(async move {
            Ok(screenpipe_bundle()?.and_then(|info| info.best_version().map(|version| Installed {
                version: version.to_owned(),
                path: Some(PathBuf::from(SCREENPIPE_APP)),
                channel: self.name().into(),
                ..Installed::default()
            })))
        })
    }

    fn latest<'a>(&'a self, ctx: &'a ProviderContext, _target: &'a Target) -> BoxFuture<'a, Result<Option<Latest>>> {
        Box::pin(async move {
            let Some((arch, _)) = screenpipe_arch() else { return Ok(None) };
            let bundle = screenpipe_bundle()?;
            let current = bundle.as_ref().and_then(AppBundleInfo::best_version);
            let manifest = screenpipe_manifest(ctx, arch, current.unwrap_or("0.0.0")).await?;
            let version = manifest.as_ref().as_ref().map(|metadata| metadata.version.as_str()).or(current);
            if let (Some(offered), Some(installed)) = (version, current) {
                if version_cmp(offered, installed).is_lt() {
                    return Err(AiupError::Other("Screenpipe metadata would downgrade the installed app.".into()));
                }
            }
            Ok(version.map(|version| available_version(version.to_owned(), "Screenpipe stable updater")))
        })
    }

    fn extras<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, Result<Vec<PackageRecord>>> {
        Box::pin(async move {
            if !on_macos(ctx) {
                return Ok(Vec::new());
            }
            let Some(info) = screenpipe_bundle()? else {
                return Ok(Vec::new());
            };
            let Some(version) = info.best_version().map(str::to_owned) else {
                return Ok(Vec::new());
            };
            let description = info.display_name.or(info.name).unwrap_or_default();
            Ok(vec![PackageRecord {
                manager: self.name().into(),
                name: "screenpipe".into(),
                version,
                explicit: true,
                path: Some(PathBuf::from(SCREENPIPE_APP)),
                description,
                ..PackageRecord::default()
            }])
        })
    }

    fn install<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(self.action(ctx, target, "install"))
    }

    fn update<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(self.action(ctx, target, "update"))
    }
}

// Stage on the destination filesystem. renamex_np exchanges the complete
// bundles in one operation, or installs exclusively when no bundle existed.
const SCREENPIPE_HELPER: &str = r#"
set -eu
umask 077
url=$1
previous=$2
offered=$3
app=/Applications/screenpipe.app
work=$(/usr/bin/mktemp -d /Applications/.aiup-screenpipe.XXXXXXXX)
image=$work/screenpipe.dmg
mount=$work/mount
staged=$work/staged.app
lock=/Applications/.aiup-screenpipe-activation
mounted=0
locked=0

cleanup() {
    status=$?
    trap - EXIT HUP INT TERM
    if [ "$mounted" = 1 ]; then
        /usr/bin/hdiutil detach "$mount" >/dev/null 2>&1 ||
            /usr/bin/hdiutil detach -force "$mount" >/dev/null 2>&1 || status=1
    fi
    /bin/rm -rf "$staged" || status=1
    /bin/rm -f "$image" || status=1
    /bin/rmdir "$mount" "$work" || status=1
    if [ "$locked" = 1 ]; then
        /bin/rmdir "$lock" || status=1
    fi
    exit "$status"
}
trap cleanup EXIT
trap 'exit 130' HUP INT TERM
/bin/mkdir "$mount"

reject() {
    printf '%s\n' "$1" >&2
    exit 1
}
plist_value() {
    /usr/bin/plutil -extract "$2" raw -o - "$1/Contents/Info.plist"
}
bundle_version() {
    value=$(plist_value "$1" CFBundleShortVersionString 2>/dev/null) || value=
    if [ -n "$value" ]; then
        printf '%s\n' "$value"
    else
        plist_value "$1" CFBundleVersion
    fi
}
team_id() {
    signing=$(/usr/bin/codesign -dv --verbose=4 "$1" 2>&1) || return 1
    printf '%s\n' "$signing" | /usr/bin/sed -n 's/^TeamIdentifier=//p'
}
verify_staged() {
    [ "$(plist_value "$1" CFBundleIdentifier)" = "screenpi.pe" ] &&
        [ "$(bundle_version "$1")" = "$offered" ] &&
        /usr/bin/codesign --verify --deep --strict "$1"
}

case "$url" in
    'https://screenpipe.com/api/download?platform=macos-arm&channel=stable'|\
    'https://screenpipe.com/api/download?platform=macos-intel&channel=stable') ;;
    *) reject "Refused an unofficial Screenpipe DMG URL." ;;
esac
/usr/bin/curl --disable --fail --silent --show-error --location --proto '=https' \
    --proto-redir '=https' --max-redirs 5 --connect-timeout 10 --max-time 900 \
    --max-filesize 1073741824 --output "$image" "$url"
mounted=1
/usr/bin/hdiutil attach -nobrowse -readonly -mountpoint "$mount" "$image" >/dev/null
source=
for candidate in "$mount"/*.app; do
    [ -d "$candidate" ] && [ ! -L "$candidate" ] || continue
    [ "$(plist_value "$candidate" CFBundleIdentifier 2>/dev/null)" = "screenpi.pe" ] || continue
    [ -z "$source" ] || reject "The Screenpipe disk image contains multiple matching apps."
    source=$candidate
done
[ -n "$source" ] || reject "The Screenpipe disk image has no matching app."
verify_staged "$source" || reject "The Screenpipe DMG signature or advertised version does not match."
/usr/sbin/spctl --assess --type execute "$source" ||
    reject "The Screenpipe app did not pass Gatekeeper assessment."
/usr/bin/ditto "$source" "$staged"
verify_staged "$staged" || reject "The staged Screenpipe app failed verification."
/usr/bin/hdiutil detach "$mount" >/dev/null
mounted=0

/bin/mkdir "$lock" || reject "Another Screenpipe replacement is in progress."
locked=1
running=$(/bin/ps -axww -o command=) || reject "Could not check for running Screenpipe processes."
if printf '%s\n' "$running" | /usr/bin/grep -iqF "$app/Contents/"; then
    reject "Close Screenpipe and run aiup again."
fi
[ ! -L "$app" ] || reject "The Screenpipe app path is a symlink."
if [ -n "$previous" ]; then
    [ "$(plist_value "$app" CFBundleIdentifier)" = "screenpi.pe" ] &&
        [ "$(bundle_version "$app")" = "$previous" ] ||
        reject "The installed Screenpipe app changed. Run aiup again."
    /usr/bin/codesign --verify --deep --strict "$app" ||
        reject "Could not verify the installed Screenpipe signing identity."
    old_team=$(team_id "$app")
    new_team=$(team_id "$staged")
    [ -n "$old_team" ] && [ "$old_team" != "not set" ] && [ "$old_team" = "$new_team" ] ||
        reject "The Screenpipe DMG signer differs from the installed app."
    flag=2
else
    flag=4
fi
/usr/bin/env -i /usr/bin/ruby --disable-gems -rfiddle/import -e '
module Darwin
  extend Fiddle::Importer
  dlload "/usr/lib/libSystem.B.dylib"
  extern "int renamex_np(const char *, const char *, unsigned int)"
end
unless Darwin.renamex_np(ARGV[0], ARGV[1], Integer(ARGV[2])) == 0
  abort SystemCallError.new("Could not activate the Screenpipe app", Fiddle.last_error).message
end
' -- "$staged" "$app" "$flag"
"#;
