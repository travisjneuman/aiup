//! Resolves installed software and prepares ordered execution stages.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::error::{AiupError, Result};
use crate::model::{Action, ExecutionLane, Installed, Latest, Privilege, Target};
use crate::providers::{OWNER_ORDER, empty_action, is_transport_last, make_step, single_step_action};
use crate::versions::{channel_vercmp, version_is_greater};

use super::channels::{entry_targets, resolve_channel};
use super::prefs::{valid_name, valid_package};
use super::{EngineContext, RunRequest};

pub(crate) const SYSTEM_ORDER: &[&str] = &[
    "pacman", "aur", "apt", "dnf", "zypper", "fwupd", "flatpak", "snap",
    "winget", "scoop", "choco", "windows-update", "softwareupdate", "mas",
];
pub(crate) const SCOPED_APT_NOTE: &str = "Refresh package lists before updating individual packages.";
const INFRA_ORDER: &[&str] = &["brew", "npm", "uv", "mise", "rustup"];
const BULK_MANAGERS: &[&str] = &["mise", "vscode-ext"];

#[derive(Debug, Clone)]
pub struct PlannedJob {
    pub action: Action,
    pub installed: Option<Installed>,
    pub latest: Option<Latest>,
    pub system_manager: Option<String>,
}

pub(crate) fn is_system_manager(channel: &str) -> bool {
    SYSTEM_ORDER.contains(&channel)
}

pub(crate) fn package_id(id: &str) -> Option<(&str, &str)> {
    let (manager, name) = id.strip_prefix("pkg:")?.split_once(':')?;
    (valid_name(manager) && (valid_package(name) || name == "*")).then_some((manager, name))
}

fn package_target(manager: &str, name: &str) -> Target {
    Target {
        id: format!("pkg:{manager}:{name}"), channel: manager.to_owned(), spec: name.to_owned(),
        label: name.to_owned(), is_bulk: name == "*", ..Target::default()
    }
}

pub(crate) fn direct_target(id: &str) -> Option<Target> {
    if let Some((manager, name)) = package_id(id) {
        return Some(package_target(manager, name));
    }
    for (prefix, channel) in [
        ("usr:", "recipe"), ("mas:", "mas"), ("bc:", "brew-cask"),
        ("bf:", "brew"), ("system:", ""),
    ] {
        if let Some(spec) = id.strip_prefix(prefix).filter(|name| valid_package(name)) {
            return Some(Target {
                id: id.to_owned(),
                channel: if channel.is_empty() { spec } else { channel }.to_owned(),
                spec: spec.to_owned(),
                label: spec.to_owned(),
                is_system: prefix == "system:",
                ..Target::default()
            });
        }
    }
    None
}

pub(crate) fn transport(target: &Target) -> bool {
    is_transport_last(&target.id, &target.spec)
        || target.id.split(':').next_back().is_some_and(|id| id.to_ascii_lowercase().starts_with("tailscale"))
        || target.spec.rsplit(['/', ':']).next().is_some_and(|spec| spec.to_ascii_lowercase().starts_with("tailscale"))
        || (target.channel == "mas" && target.spec == "1475387142")
}

fn lane(target: &Target) -> ExecutionLane {
    if transport(target) {
        return ExecutionLane::TransportLast;
    }
    if target.is_system {
        return ExecutionLane::System;
    }
    if INFRA_ORDER.contains(&target.id.as_str())
        || matches!(target.channel.as_str(), "mise" | "rustup")
        || (target.is_bulk && INFRA_ORDER.contains(&target.channel.as_str()))
    {
        return ExecutionLane::Infra;
    }
    let manager = match target.channel.as_str() {
        "brew-cask" => "brew",
        "npm" | "pnpm" | "bun" => "npm",
        "uv" | "pipx" => "python",
        "cargo" | "rustup" => "rust",
        "vscode-ext" => "editor",
        "dmg" | "screenpipe-dmg" | "script" | "app" => "vendor",
        channel => channel,
    };
    ExecutionLane::User(manager.to_owned())
}

fn order(action: &Action) -> (u8, usize) {
    match &action.lane {
        ExecutionLane::System => (
            0, SYSTEM_ORDER.iter().position(|name| *name == action.target.channel).unwrap_or(usize::MAX),
        ),
        ExecutionLane::Infra => {
            let index = INFRA_ORDER.iter().position(|name| {
                *name == action.target.id || *name == action.target.channel
            }).unwrap_or(usize::MAX / 2);
            (1, index * 2 + usize::from(action.target.is_bulk))
        }
        ExecutionLane::User(_) => (2, 0),
        ExecutionLane::TransportLast => (3, 0),
    }
}

pub(crate) async fn installed_targets(ctx: &EngineContext) -> Result<Vec<(Target, Installed)>> {
    let permits = Arc::new(Semaphore::new(ctx.config.check_workers.max(1)));
    let ctx = Arc::new(ctx.clone());
    let mut tasks = JoinSet::new();
    for (index, entry) in ctx.catalog.all_for_platform(ctx.provider_ctx.platform).into_iter().enumerate() {
        let (entry, ctx, permits) = (entry.clone(), Arc::clone(&ctx), Arc::clone(&permits));
        tasks.spawn(async move {
            let _permit = permits.acquire().await.ok()?;
            let mut resolution = resolve_channel(&ctx, &entry).await;
            let selected = resolution.copies.iter().position(|(target, _)| Some(target) == resolution.target.as_ref());
            let copy = match selected {
                Some(index) => resolution.copies.swap_remove(index),
                None => resolution.copies.into_iter().next()?,
            };
            Some((index, copy))
        });
    }
    let mut catalog = Vec::new();
    while let Some(task) = tasks.join_next().await {
        if let Some(copy) = task.map_err(|err| AiupError::Other(format!("Could not read installed tools. {err}")))? {
            catalog.push(copy);
        }
    }
    catalog.sort_by_key(|(index, _)| *index);
    let mut output: Vec<_> = catalog.into_iter().map(|(_, copy)| copy).collect();
    output.extend(package_targets(&ctx).await);
    Ok(output)
}

pub(crate) async fn package_targets(ctx: &EngineContext) -> Vec<(Target, Installed)> {
    let mut covered = BTreeSet::new();
    for entry in ctx.catalog.all_for_platform(ctx.provider_ctx.platform) {
        for target in entry_targets(entry, ctx.provider_ctx.platform) {
            let name = target.spec.split_whitespace().next().unwrap_or(&target.spec);
            covered.insert((target.channel, name.to_ascii_lowercase()));
        }
    }

    let mut output = Vec::new();
    let mut seen_paths = BTreeMap::new();
    for &manager in OWNER_ORDER {
        let Some(provider) = ctx.registry.get(manager) else { continue };
        if manager == "recipe" || !provider.is_available(&ctx.provider_ctx).await {
            continue;
        }
        let Ok(records) = provider.extras(&ctx.provider_ctx).await else { continue };
        for record in records {
            if !record.explicit || !valid_package(&record.name)
                || covered.contains(&(manager.to_owned(), record.name.to_ascii_lowercase()))
            {
                continue;
            }
            if let Some(path) = &record.path {
                let key = path.canonicalize().unwrap_or_else(|_| path.clone());
                // Some managers report the same executable for a whole collection
                // of items. Only use the path to disambiguate owners across managers.
                if *seen_paths.entry(key).or_insert(manager) != manager && !transport(&package_target(manager, &record.name)) {
                    continue;
                }
            }
            let mut target = package_target(manager, &record.name);
            target.commands = record.commands;
            let installed = Installed {
                version: record.version, path: record.path, channel: manager.to_owned(),
                ..Installed::default()
            };
            output.push((target, installed));
        }
    }
    output
}

pub(crate) fn automatic_extras(manager: &str) -> bool {
    matches!(manager,
        "brew" | "brew-cask" | "scoop" | "mise" | "npm" | "pnpm" | "bun" | "uv" | "pipx"
        | "cargo" | "go" | "gem" | "vscode-ext" | "rustup" | "mas" | "nix"
    )
}

pub async fn build_plan(ctx: &EngineContext, req: &RunRequest) -> Result<Vec<PlannedJob>> {
    let mut jobs = Vec::new();
    let plain = req.tools.is_empty() && matches!(req.mode.as_str(), "" | "update" | "full" | "core");
    let explicit_system = req.system_only || req.mode == "system";
    let system_targets: BTreeSet<_> = req.tools.iter()
        .filter_map(|id| id.strip_prefix("system:")).collect();
    let inventory = if plain || explicit_system || !system_targets.is_empty() || req.mode == "npm-update" {
        installed_targets(ctx).await?
    } else {
        Vec::new()
    };
    let transport_managers: BTreeSet<String> = inventory.iter()
        .filter(|(target, _)| transport(target)).map(|(target, _)| target.channel.clone()).collect();
    let system_allowed = explicit_system || !system_targets.is_empty() || match ctx.prefs.system.as_str() {
        "auto" => true,
        "ask" => req.yes || (plain && ctx.provider_ctx.interactive && !ctx.provider_ctx.dry_run && !req.events_jsonl
            && super::confirm("Apply system updates? [y/N] ")?),
        _ => false,
    };
    let mut coverage = BTreeSet::new();
    if (plain || explicit_system || !system_targets.is_empty()) && system_allowed {
        for &manager in SYSTEM_ORDER {
            if !system_targets.is_empty() && !system_targets.contains(manager) {
                continue;
            }
            let id = format!("system:{manager}");
            let Some(target) = direct_target(&id) else { continue };
            if manager == "mas" && ctx.prefs.mas != "auto" {
                continue;
            }
            if manager == "fwupd" && !explicit_system && !system_targets.contains(manager)
                && ctx.prefs.extras_mode(manager) != "auto"
            {
                continue;
            }
            if let Some(note) = ctx.prefs.policy_reason(&id) {
                jobs.push(settled(target, None, "skipped", note));
                continue;
            }
            let Some(provider) = ctx.registry.get(manager) else { continue };
            if !provider.is_available(&ctx.provider_ctx).await {
                continue;
            }
            // Winget uses this setting to reserve its Tailscale package for a separate action.
            let mut provider_ctx = ctx.provider_ctx.clone();
            if manager == "winget" {
                provider_ctx.fleet_coordinator = true;
            }
            match provider.system_upgrade(&provider_ctx).await {
                Ok(Some(mut action)) => {
                    action.target = target;
                    action.lane = ExecutionLane::System;
                    if !action.steps.is_empty() {
                        if let Err(error) = reserve_transport(
                            ctx, &mut action, transport_managers.contains(manager),
                        ).await {
                            let result = if matches!(error, AiupError::PlatformUnsupported(_)) { "deferred" } else { "failed" };
                            jobs.push(settled(action.target, None, result, error.to_string()));
                            continue;
                        }
                        if !action.steps.is_empty() && action.result.is_empty() {
                            coverage.insert(manager.to_owned());
                        }
                    }
                    if action.steps.is_empty() && action.result.is_empty() {
                        action.result = "unchanged".into();
                    }
                    jobs.push(PlannedJob { action, installed: None, latest: None, system_manager: None });
                }
                Ok(None) => {}
                Err(err) => jobs.push(settled(target, None, "failed", err.to_string())),
            }
        }
    }

    if plain || explicit_system || !system_targets.is_empty() || req.mode == "npm-update" {
        let mut bulk = BTreeMap::<String, Vec<(Target, Installed)>>::new();
        for (target, installed) in inventory {
            if (explicit_system || !system_targets.is_empty()) && !transport(&target) {
                continue;
            }
            if !system_targets.is_empty() && !system_targets.contains(target.channel.as_str()) {
                continue;
            }
            if req.mode == "npm-update" && target.channel != "npm" && target.id != "npm" {
                continue;
            }
            if plain && !system_allowed && is_system_manager(&target.channel) && !transport(&target) {
                if !target.id.starts_with("pkg:") {
                    jobs.push(settled(target, Some(installed), "deferred", "System upgrades are disabled for this run.".into()));
                }
                continue;
            }
            if package_id(&target.id).is_some()
                && !automatic_extras(&target.channel) && !coverage.contains(&target.channel) && !transport(&target)
            {
                continue;
            }
            if BULK_MANAGERS.contains(&target.channel.as_str()) && package_id(&target.id).is_some() {
                bulk.entry(target.channel.clone()).or_default().push((target, installed));
            } else {
                jobs.push(plan_one(ctx, req, target, Some(installed), &coverage).await);
            }
        }
        for (manager, members) in bulk {
            // A bulk update cannot honor a hold or exclusion on an individual item.
            if members.iter().any(|(target, _)| ctx.prefs.policy_reason(&target.id).is_some()) {
                for (target, installed) in members {
                    jobs.push(plan_one(ctx, req, target, Some(installed), &coverage).await);
                }
            } else {
                jobs.push(plan_one(ctx, req, package_target(&manager, "*"), None, &coverage).await);
            }
        }
        if plain {
            for manager in ["rustup", "vscode-ext"] {
                if !jobs.iter().any(|job| job.action.target.channel == manager) && !bulk_hold(ctx, manager) {
                    jobs.push(plan_one(ctx, req, package_target(manager, "*"), None, &coverage).await);
                }
            }
        }
        if plain && ctx.prefs.recipes == "on" {
            match crate::catalog::load_recipes(&ctx.paths, ctx.provider_ctx.platform, true) {
                Ok(entries) => {
                    for entry in entries {
                        if let Some(recipe) = entry.recipe {
                            if let Some(target) = direct_target(&recipe.item_id()) {
                                jobs.push(plan_one(ctx, req, target, None, &coverage).await);
                            }
                        }
                    }
                }
                Err(err) => {
                    let target = Target { id: "recipes".into(), channel: "recipe".into(), ..Target::default() };
                    jobs.push(settled(target, None, "failed", err.to_string()));
                }
            }
        }
    }

    let mut seen = BTreeSet::new();
    for name in &req.tools {
        let id = ctx.catalog.resolve_id(name).unwrap_or(name);
        if id.starts_with("system:") || !seen.insert(id) {
            continue;
        }
        let (target, installed) = if let Some(entry) = ctx.catalog.get(id) {
            let resolution = resolve_channel(ctx, entry).await;
            if let Some(target) = resolution.target {
                if resolution.installed.is_none() && !resolution.note.is_empty() {
                    jobs.push(settled(target, None, "unverified", resolution.note));
                    continue;
                }
                (target, resolution.installed)
            } else {
                let target = Target { id: id.to_owned(), ..Target::default() };
                let note = if resolution.note.is_empty() { "No available channel on this platform.".into() } else { resolution.note };
                jobs.push(settled(target, None, "skipped", note));
                continue;
            }
        } else if let Some(target) = direct_target(id) {
            (target, None)
        } else {
            jobs.push(settled(
                Target { id: id.to_owned(), ..Target::default() }, None, "failed",
                "Unknown tool.".into(),
            ));
            continue;
        };
        jobs.push(plan_one(ctx, req, target, installed, &coverage).await);
    }
    let mut unique = BTreeSet::new();
    jobs.retain(|job| unique.insert(job.action.target.id.clone()));
    jobs.sort_by_key(|job| order(&job.action));
    Ok(jobs)
}

fn settled(target: Target, installed: Option<Installed>, result: &str, note: String) -> PlannedJob {
    let mut action = empty_action(&target, "update", note, Some(result));
    action.lane = lane(&target);
    PlannedJob { action, installed, latest: None, system_manager: None }
}

async fn reserve_transport(ctx: &EngineContext, action: &mut Action, installed: bool) -> Result<()> {
    let manager = action.target.channel.as_str();
    if manager == "winget" {
        return Ok(());
    }
    if manager == "pacman" && action.steps.iter().any(|step| step.program != "pacman") {
        if ctx.provider_ctx.is_ssh() || ctx.provider_ctx.fleet_coordinator {
            let Some(provider) = ctx.registry.get(manager) else { return Ok(()) };
            let tailscale_pending = provider.outdated(&ctx.provider_ctx).await.map_or(true, |updates| {
                updates.into_keys().any(|name| transport(&package_target(manager, &name)))
            });
            if tailscale_pending {
                return Err(AiupError::PlatformUnsupported(
                    "Omarchy's whole-system updater cannot reserve Tailscale for the final stage.".into(),
                ));
            }
        }
        return Ok(());
    }
    if !installed { return Ok(()); }
    for step in &mut action.steps {
        match manager {
            "pacman" => step.args.extend(["--ignore".into(), "tailscale*".into()]),
            "aur" if step.args.iter().any(|arg| arg == "-Sua") => {
                step.args.extend(["--ignore".into(), "tailscale*".into()]);
            }
            "dnf" => step.args.push("--exclude=tailscale*".into()),
            _ => {}
        }
    }
    if matches!(manager, "pacman" | "dnf")
        || (manager == "aur" && action.steps.iter().all(|step| step.args.iter().any(|arg| arg == "--ignore")))
    {
        return Ok(());
    }
    let Some(provider) = ctx.registry.get(manager) else { return Ok(()) };
    let mut steps = Vec::new();
    if manager == "apt" {
        steps.extend(action.steps.iter().filter(|step| step.args.iter().any(|arg| arg == "update")).cloned());
        // Re-evaluate named upgrades after this refresh in the executor.
        action.note = SCOPED_APT_NOTE.into();
        action.steps = steps;
        return Ok(());
    }
    if manager == "scoop" {
        // The first step refreshes Scoop's buckets. Replace only its bulk app upgrade.
        steps.extend(action.steps.first().cloned());
    }
    let mut names: Vec<_> = provider.outdated(&ctx.provider_ctx).await?.into_keys().collect();
    names.sort_unstable();
    for name in names.into_iter().filter(|name| valid_package(name)) {
        let target = package_target(manager, &name);
        if transport(&target) {
            continue;
        }
        let package = provider.update(&ctx.provider_ctx, &target).await?;
        if !package.result.is_empty() || package.steps.is_empty() {
            return Err(AiupError::Other(format!("Could not safely separate the {manager} upgrade for {name}.")));
        }
        steps.extend(package.steps);
    }
    action.steps = steps;
    Ok(())
}

fn bulk_hold(ctx: &EngineContext, manager: &str) -> bool {
    let prefix = format!("pkg:{manager}:");
    ctx.prefs.excluded.iter().chain(ctx.prefs.holds.keys()).any(|id| {
        id.starts_with(&prefix) && ctx.prefs.policy_reason(id).is_some()
    })
}

async fn plan_one(
    ctx: &EngineContext,
    req: &RunRequest,
    target: Target,
    mut installed: Option<Installed>,
    coverage: &BTreeSet<String>,
) -> PlannedJob {
    let result = |installed, state, note| settled(target.clone(), installed, state, note);
    if transport(&target) && req.defer_transport_last && ctx.provider_ctx.fleet_coordinator {
        return result(installed, "deferred", "Deferred until remote hosts finish.".into());
    }
    if let Some(note) = ctx.prefs.policy_reason(&target.id) {
        return result(installed, "skipped", note);
    }
    if target.is_bulk && bulk_hold(ctx, &target.channel) {
        return result(installed, "skipped", "An individual item is held or excluded.".into());
    }
    let package_mode = ctx.prefs.extras_mode(&target.channel);
    if (target.channel == "recipe" && ctx.prefs.recipes == "off")
        || (target.channel == "mas" && ctx.prefs.mas == "off")
        || (target.id.starts_with("pkg:") && package_mode == "off")
    {
        return result(installed, "skipped", "Disabled by preference.".into());
    }
    let no_install = req.no_install || match req.mode.as_str() {
        "retry" => false,
        "resume" | "update" | "npm-update" => true,
        _ => req.tools.is_empty(),
    };
    let Some(provider) = ctx.registry.get(&target.channel) else {
        return result(installed, "skipped", "No provider for this platform.".into());
    };
    if !provider.is_available(&ctx.provider_ctx).await {
        return result(installed, "skipped", "The package manager is unavailable.".into());
    }
    let is_cask = target.channel == "brew-cask";
    if installed.as_ref().is_none_or(|before| is_cask && before.detail.is_empty()) {
        match provider.installed(&ctx.provider_ctx, &target).await {
            Ok(value) => installed = value,
            Err(error) => return result(None, "unverified", error.to_string()),
        }
    }
    let kind = match (req.mode.as_str(), installed.is_some()) {
        ("remove" | "uninstall", true) => "remove",
        ("remove" | "uninstall", false) => {
            return result(installed, "skipped", "Already absent.".into());
        }
        ("import" | "install", true) => {
            return result(installed, "unchanged", "Already installed.".into());
        }
        (_, true) => "update",
        (_, false) if no_install || target.id.starts_with("usr:") => {
            return result(installed, "skipped", "Not installed.".into());
        }
        _ => "install",
    };
    if kind == "update" && coverage.contains(&target.channel) && !transport(&target) {
        let mut job = result(installed, "", String::new());
        job.action.system_covered = true;
        job.system_manager = Some(target.channel);
        return job;
    }

    let latest = if kind == "update" && !target.is_bulk {
        provider.latest(&ctx.provider_ctx, &target).await.ok().flatten()
    } else {
        None
    };
    if (target.id.starts_with("pkg:") && package_mode == "report")
        || (target.channel == "mas" && ctx.prefs.mas == "report")
    {
        let mut job = result(installed, "deferred", "Report-only preference.".into());
        job.latest = latest;
        return job;
    }
    if kind == "update" && !ctx.provider_ctx.force && (is_cask || !transport(&target)) {
        if let (Some(before), Some(latest)) = (&installed, &latest) {
            let record = before.detail.strip_prefix("Homebrew record:").unwrap_or_default().trim();
            let cask_record_is_stale = is_cask
                && (record.is_empty() || version_is_greater(&latest.version, record));
            if !cask_record_is_stale && !before.version.is_empty() && !latest.version.is_empty()
                && channel_vercmp(&target.channel, &latest.version, &before.version) != Ordering::Greater
            {
                return result(installed, "unchanged", String::new());
            }
        }
    }

    let action = match kind {
        "remove" => provider.remove(&ctx.provider_ctx, &target).await,
        "install" => provider.install(&ctx.provider_ctx, &target).await,
        "update" if target.channel == "pacman" && transport(&target) => {
            let step = make_step(
                "pacman", vec!["-S".into(), "--needed".into(), "--noconfirm".into(), "--".into(), target.spec.clone()],
                Privilege::Sudo, 1800, "Update the Tailscale package",
            );
            Ok(single_step_action(&target, kind, step, ExecutionLane::TransportLast))
        }
        _ => provider.update(&ctx.provider_ctx, &target).await,
    };
    match action {
        Ok(mut action) => {
            action.target = target;
            action.lane = lane(&action.target);
            PlannedJob { action, installed, latest, system_manager: None }
        }
        Err(err) => result(installed, "failed", err.to_string()),
    }
}
