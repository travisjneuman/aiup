//! Resolves installed software and prepares ordered execution stages.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::catalog::Catalog;
use crate::error::{AiupError, Result};
use crate::model::{Action, ExecutionLane, Installed, Latest, PlatformKind, Privilege, Target};
use crate::providers::{OWNER_ORDER, empty_action, is_transport_last, make_step, single_step_action};
use crate::providers::vendor_recipe::own_updater_step;
use crate::redact::sanitize_and_redact;
use crate::versions::{channel_vercmp, version_is_greater};

use super::channels::{
    best_copy, default_provider_channel, entry_targets, provider_available, resolve_channel,
    resolve_channel_with_errors,
};
use super::prefs::{Preferences, valid_name, valid_package};
use super::{EngineContext, RunRequest};

pub(crate) const SYSTEM_ORDER: &[&str] = &[
    "pacman", "aur", "apt", "dnf", "zypper", "fwupd", "flatpak", "snap",
    "winget", "scoop", "choco", "windows-update", "softwareupdate", "mas",
];
pub(crate) const SCOPED_APT_NOTE: &str = "Refresh package lists before updating individual packages.";
const INFRA_ORDER: &[&str] = &["brew", "npm", "pnpm", "bun", "uv", "mise", "rustup"];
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

fn system_hold_reason(ctx: &EngineContext, manager: &str) -> Option<String> {
    if !is_system_manager(manager) {
        return None;
    }
    ctx.prefs.policy_reason(&format!("system:{manager}")).or_else(|| {
        // A bare catalog ID protects that tool alone, even if it names a manager.
        if ctx.catalog.get(manager).is_none() {
            ctx.prefs.policy_reason(manager)
        } else {
            None
        }
    })
}

pub(crate) fn canonical_package_key(channel: &str, raw: &str) -> String {
    let token = raw.split_whitespace().next().unwrap_or(raw).trim();
    match channel {
        "uv" | "pipx" => {
            let base = token
                .split(['[', '=', '<', '>', '~', '!', '@'])
                .next()
                .unwrap_or(token);
            base.split(['-', '_', '.'])
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join("-")
                .to_ascii_lowercase()
        }
        "scoop" => token
            .rsplit_once('/')
            .map_or(token, |(_, app)| app)
            .to_ascii_lowercase(),
        "brew" | "brew-cask" => token
            .rsplit('/')
            .next()
            .unwrap_or(token)
            .to_ascii_lowercase(),
        "nix" => token
            .rsplit_once('#')
            .map_or(token, |(_, pkg)| pkg)
            .to_ascii_lowercase(),
        "go" => token
            .split_once('@')
            .map_or(token, |(pkg, _)| pkg)
            .to_ascii_lowercase(),
        "winget" => token
            .split_once(':')
            .map_or(token, |(_, id)| id)
            .to_ascii_lowercase(),
        _ => token.to_ascii_lowercase(),
    }
}

pub(crate) fn target_policy_reason(
    prefs: &Preferences,
    catalog: &Catalog,
    platform: PlatformKind,
    target: &Target,
) -> Option<String> {
    if let Some(reason) = prefs.policy_reason(&target.id) {
        return Some(reason);
    }
    if target.is_system || target.is_bulk || target.channel.is_empty() {
        return None;
    }
    let raw_spec = target.spec.split_whitespace().next().unwrap_or(&target.spec).trim();
    // Winget can return IDs without their source. For other managers the
    // preference matcher handles version suffixes and keeps source qualifiers.
    let norm_spec = if target.channel == "winget" {
        canonical_package_key(&target.channel, &target.spec)
    } else {
        raw_spec.to_owned()
    };
    let mut candidates = Vec::new();
    for spec in std::iter::once(raw_spec).chain((norm_spec != raw_spec).then_some(norm_spec.as_str())) {
        if spec.is_empty() {
            continue;
        }
        match target.channel.as_str() {
            "brew-cask" => {
                candidates.push(format!("bc:{spec}"));
                candidates.push(format!("pkg:brew-cask:{spec}"));
            }
            "brew" => {
                candidates.push(format!("bf:{spec}"));
                candidates.push(format!("pkg:brew:{spec}"));
            }
            "mas" => {
                candidates.push(format!("mas:{spec}"));
                candidates.push(format!("pkg:mas:{spec}"));
            }
            channel => {
                candidates.push(format!("pkg:{channel}:{spec}"));
            }
        }
    }
    for candidate in &candidates {
        if candidate != &target.id {
            if let Some(reason) = prefs.policy_reason(candidate) {
                return Some(reason);
            }
        }
    }
    if !norm_spec.is_empty()
        && (!prefs.excluded.is_empty() || !prefs.holds.is_empty())
        && (target.id.starts_with("pkg:")
            || target.id.starts_with("bc:")
            || target.id.starts_with("bf:")
            || target.id.starts_with("mas:"))
    {
        for entry in catalog.all_for_platform(platform) {
            if entry.id == target.id {
                continue;
            }
            if entry_targets(entry, platform).iter().any(|candidate| {
                if candidate.channel != target.channel {
                    return false;
                }
                if target.channel != "winget" {
                    super::prefs::policy_ids_match(
                        &format!("pkg:{}:{}", target.channel, raw_spec),
                        &format!("pkg:{}:{}", candidate.channel, candidate.spec),
                    )
                } else {
                    canonical_package_key(&candidate.channel, &candidate.spec) == norm_spec
                }
            }) {
                if let Some(reason) = prefs.policy_reason(&entry.id) {
                    return Some(reason);
                }
            }
        }
    }
    None
}

pub(crate) fn user_lane_key(channel: &str) -> &str {
    match channel {
        "brew-cask" => "brew",
        // agent-browser installs its Chrome, so that step waits for npm updates to agent-browser.
        "npm" | "pnpm" | "bun" | "agent-browser-chrome" => "npm",
        "uv" | "pipx" => "python",
        "cargo" | "rustup" => "rust",
        "vscode-ext" => "editor",
        "dmg" | "screenpipe-dmg" | "script" | "app" => "vendor",
        other => other,
    }
}

fn is_brew_infra_formula(target: &Target) -> bool {
    if target.channel != "brew" {
        return false;
    }
    let name = canonical_package_key("brew", &target.spec);
    let base = name.split_once('@').map_or(name.as_str(), |(base, _)| base);
    matches!(
        base,
        "node" | "nodejs" | "npm" | "pnpm" | "bun" | "deno"
            | "python" | "python3" | "uv" | "pipx"
            | "ruby" | "go" | "rust" | "rustup" | "mise"
            | "icu4c" | "openssl" | "ca-certificates"
            | "libuv" | "libnghttp2" | "c-ares" | "brotli"
            | "sqlite" | "readline" | "libffi" | "xz" | "zlib" | "zstd"
            | "mpdecimal" | "gdbm" | "pcre2" | "gettext" | "libyaml" | "gmp"
            | "pkgconf" | "pkg-config" | "simdjson" | "uvwasi" | "llvm" | "gcc"
    )
}

pub(crate) fn package_id(id: &str) -> Option<(&str, &str)> {
    let (manager, name) = id.strip_prefix("pkg:")?.split_once(':')?;
    (valid_name(manager) && (name == "*" || super::prefs::valid_package_spec(manager, name)))
        .then_some((manager, name))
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
        || is_brew_infra_formula(target)
    {
        return ExecutionLane::Infra;
    }
    ExecutionLane::User(user_lane_key(&target.channel).to_owned())
}

fn order(action: &Action) -> (u8, usize) {
    match &action.lane {
        ExecutionLane::System => (
            0, SYSTEM_ORDER.iter().position(|name| *name == action.target.channel).unwrap_or(usize::MAX),
        ),
        ExecutionLane::Infra => {
            if action.target.id == "brew" {
                return (1, 0);
            }
            if action.target.channel == "brew" {
                return (1, 1);
            }
            let index = INFRA_ORDER
                .iter()
                .position(|name| *name == action.target.id)
                .or_else(|| INFRA_ORDER.iter().position(|name| *name == action.target.channel))
                .unwrap_or(usize::MAX / 4);
            (1, 2 + index * 2 + usize::from(action.target.is_bulk))
        }
        ExecutionLane::User(_) => (2, 0),
        ExecutionLane::TransportLast => (3, 0),
    }
}

pub(crate) async fn installed_targets(ctx: &EngineContext) -> Result<Vec<(Target, Installed)>> {
    Ok(installed_targets_with_errors(ctx).await?.0)
}

pub(crate) async fn installed_targets_with_errors(
    ctx: &EngineContext,
) -> Result<(Vec<(Target, Installed)>, BTreeSet<String>, bool)> {
    let permits = Arc::new(Semaphore::new(ctx.config.check_workers.max(1)));
    let ctx_arc = Arc::new(ctx.clone());
    let mut tasks = JoinSet::new();
    for (index, entry) in ctx.catalog.all_for_platform(ctx.provider_ctx.platform).into_iter().enumerate() {
        let (entry, ctx, permits) = (entry.clone(), Arc::clone(&ctx_arc), Arc::clone(&permits));
        tasks.spawn(async move {
            let _permit = permits.acquire().await.ok()?;
            let (mut resolution, read_errors) = resolve_channel_with_errors(&ctx, &entry).await;
            let failed_channels: Vec<String> = read_errors.into_iter().map(|(ch, _)| ch).collect();
            let selected = resolution
                .copies
                .iter()
                .position(|(target, _)| Some(target) == resolution.target.as_ref());
            let copy = match selected {
                Some(pos) => Some(resolution.copies.swap_remove(pos)),
                None => {
                    let default = default_provider_channel(&entry, ctx.provider_ctx.platform);
                    let best_pos = best_copy(&resolution.copies, &default).and_then(|best| {
                        resolution.copies.iter().position(|(target, _)| target == &best.0)
                    });
                    best_pos.map(|pos| resolution.copies.swap_remove(pos))
                }
            };
            Some((index, copy, failed_channels))
        });
    }
    let packages_fut = package_targets_filtered_with_errors(ctx, Arc::clone(&permits), |_| true);
    let catalog_fut = async {
        let mut catalog = Vec::new();
        let mut failed_providers = BTreeSet::new();
        while let Some(task) = tasks.join_next().await {
            if let Some((index, copy, failed_channels)) =
                task.map_err(|err| AiupError::Other(format!("Could not read installed tools. {err}")))?
            {
                failed_providers.extend(failed_channels);
                if let Some(copy) = copy {
                    catalog.push((index, copy));
                }
            }
        }
        catalog.sort_by_key(|(index, _)| *index);
        Ok::<_, AiupError>((
            catalog.into_iter().map(|(_, copy)| copy).collect::<Vec<_>>(),
            failed_providers,
        ))
    };
    let (catalog, (packages, extra_errors, extras_task_failed)) = tokio::join!(catalog_fut, packages_fut);
    let (mut output, mut failed_providers) = catalog?;
    for (manager, _) in extra_errors {
        failed_providers.insert(manager);
    }
    output.extend(packages);
    Ok((output, failed_providers, extras_task_failed))
}

async fn package_targets_filtered_with_errors<F>(
    ctx: &EngineContext,
    permits: Arc<Semaphore>,
    allow_manager: F,
) -> (Vec<(Target, Installed)>, Vec<(String, String)>, bool)
where
    F: Fn(&str) -> bool,
{
    let platform = ctx.provider_ctx.platform;
    let mut covered = BTreeSet::new();
    for entry in ctx.catalog.all_for_platform(platform) {
        for target in entry_targets(entry, platform) {
            let raw = target
                .spec
                .split_whitespace()
                .next()
                .unwrap_or(&target.spec)
                .to_ascii_lowercase();
            let canonical = canonical_package_key(&target.channel, &target.spec);
            if !canonical.is_empty() {
                covered.insert((target.channel.clone(), canonical));
            }
            if !raw.is_empty() {
                covered.insert((target.channel, raw));
            }
        }
    }

    let mut tasks = JoinSet::new();
    for (order_index, &manager) in OWNER_ORDER.iter().enumerate() {
        if manager == "recipe" || !allow_manager(manager) {
            continue;
        }
        let Some(provider) = ctx.registry.get(manager) else { continue };
        let provider_ctx = ctx.provider_ctx.clone();
        let permits = Arc::clone(&permits);
        tasks.spawn(async move {
            let _permit = permits.acquire().await.ok()?;
            if !provider_available(&provider_ctx, provider.as_ref()).await {
                return None;
            }
            let result = provider.extras(&provider_ctx).await;
            Some((order_index, manager, result))
        });
    }

    let mut collected = Vec::new();
    let mut task_failed = false;
    while let Some(task) = tasks.join_next().await {
        match task {
            Ok(Some(entry)) => collected.push(entry),
            Ok(None) => {}
            Err(_) => task_failed = true,
        }
    }
    collected.sort_by_key(|(order_index, _, _)| *order_index);

    let mut output = Vec::new();
    let mut errors = Vec::new();
    let mut seen_paths = BTreeMap::new();
    for (_, manager, result) in collected {
        let records = match result {
            Ok(records) => records,
            Err(err) => {
                errors.push((manager.to_owned(), sanitize_and_redact(&err.to_string())));
                continue;
            }
        };
        for record in records {
            let canonical = canonical_package_key(manager, &record.name);
            let raw = record.name.to_ascii_lowercase();
            if !record.explicit
                || !valid_package(&record.name)
                || covered.contains(&(manager.to_owned(), canonical))
                || covered.contains(&(manager.to_owned(), raw))
            {
                continue;
            }
            if let Some(path) = &record.path {
                let key = path.canonicalize().unwrap_or_else(|_| path.clone());
                // Some managers report the same executable for a whole collection
                // of items. Only use the path to disambiguate owners across managers.
                if *seen_paths.entry(key).or_insert(manager) != manager
                    && !transport(&package_target(manager, &record.name))
                {
                    continue;
                }
            }
            let mut target = package_target(manager, &record.name);
            target.commands = record.commands;
            let installed = Installed {
                version: record.version,
                path: record.path,
                channel: manager.to_owned(),
                ..Installed::default()
            };
            output.push((target, installed));
        }
    }
    (output, errors, task_failed)
}

pub(crate) fn automatic_extras(manager: &str) -> bool {
    matches!(manager,
        "brew" | "brew-cask" | "scoop" | "mise" | "npm" | "pnpm" | "bun" | "uv" | "pipx"
        | "cargo" | "go" | "gem" | "vscode-ext" | "rustup" | "mas" | "nix"
    )
}

struct ProviderFailure {
    catalog_count: usize,
    extras_failed: bool,
    system_failed: bool,
    error: String,
}

fn join_prose(parts: &[String]) -> String {
    match parts {
        [] => String::new(),
        [one] => one.clone(),
        [one, two] => format!("{one} and {two}"),
        _ => {
            let last = &parts[parts.len() - 1];
            let head = parts[..parts.len() - 1].join(", ");
            format!("{head}, and {last}")
        }
    }
}

struct DiscoveredItem {
    target: Target,
    installed: Option<Installed>,
    migrate_from: Vec<(Target, Installed)>,
    settled_override: Option<(&'static str, String)>,
}

async fn discover_inventory<FC, FM>(
    ctx: &EngineContext,
    respect_explicit_picks: bool,
    allow_catalog: FC,
    allow_manager: FM,
) -> Result<(Vec<DiscoveredItem>, BTreeMap<String, ProviderFailure>)>
where
    FC: Fn(&crate::model::CatalogEntry) -> bool,
    FM: Fn(&str) -> bool,
{
    let permits = Arc::new(Semaphore::new(ctx.config.check_workers.max(1)));
    let ctx_arc = Arc::new(ctx.clone());
    let mut tasks = JoinSet::new();
    for (index, entry) in ctx
        .catalog
        .all_for_platform(ctx.provider_ctx.platform)
        .into_iter()
        .filter(|entry| allow_catalog(entry))
        .enumerate()
    {
        let (entry, ctx, permits) = (entry.clone(), Arc::clone(&ctx_arc), Arc::clone(&permits));
        tasks.spawn(async move {
            let _permit = permits.acquire().await.ok()?;
            let (mut resolution, read_errors) = resolve_channel_with_errors(&ctx, &entry).await;
            if resolution.copies.is_empty() {
                return (!read_errors.is_empty()).then_some((index, None, read_errors, false));
            }
            let selected = resolution
                .copies
                .iter()
                .position(|(target, _)| Some(target) == resolution.target.as_ref());
            if let Some(pos) = selected {
                let (target, installed) = resolution.copies.swap_remove(pos);
                return Some((
                    index,
                    Some(DiscoveredItem {
                        target,
                        installed: Some(installed),
                        migrate_from: Vec::new(),
                        settled_override: None,
                    }),
                    read_errors,
                    true,
                ));
            }
            let default = default_provider_channel(&entry, ctx.provider_ctx.platform);
            let explicit_pick = ctx.channels.picks.contains_key(&entry.id);
            if respect_explicit_picks && explicit_pick {
                if let Some(target) = resolution.target {
                    if resolution.note.is_empty() {
                        return Some((
                            index,
                            Some(DiscoveredItem {
                                target,
                                installed: None,
                                migrate_from: resolution.copies,
                                settled_override: None,
                            }),
                            read_errors,
                            true,
                        ));
                    }
                    let best_installed = best_copy(&resolution.copies, &default)
                        .map(|(_, installed)| installed.clone());
                    return Some((
                        index,
                        Some(DiscoveredItem {
                            target,
                            installed: best_installed,
                            migrate_from: resolution.copies,
                            settled_override: Some(("unverified", resolution.note)),
                        }),
                        read_errors,
                        false,
                    ));
                }
                if !resolution.note.is_empty() {
                    let best_pos = best_copy(&resolution.copies, &default)
                        .and_then(|best| {
                            resolution.copies.iter().position(|(target, _)| target == &best.0)
                        })
                        .unwrap_or(0);
                    let (target, installed) = resolution.copies.swap_remove(best_pos);
                    return Some((
                        index,
                        Some(DiscoveredItem {
                            target,
                            installed: Some(installed),
                            migrate_from: Vec::new(),
                            settled_override: Some(("skipped", resolution.note)),
                        }),
                        read_errors,
                        true,
                    ));
                }
            }
            let best_pos = best_copy(&resolution.copies, &default)
                .and_then(|best| {
                    resolution.copies.iter().position(|(target, _)| target == &best.0)
                })
                .unwrap_or(0);
            let (target, installed) = resolution.copies.swap_remove(best_pos);
            Some((
                index,
                Some(DiscoveredItem {
                    target,
                    installed: Some(installed),
                    migrate_from: Vec::new(),
                    settled_override: None,
                }),
                read_errors,
                true,
            ))
        });
    }
    let packages_fut = package_targets_filtered_with_errors(ctx, Arc::clone(&permits), allow_manager);
    let catalog_fut = async {
        let mut catalog = Vec::new();
        let mut provider_failures = BTreeMap::<String, ProviderFailure>::new();
        while let Some(task) = tasks.join_next().await {
            let Some((index, item, read_errors, installed_any)) = task.map_err(|err| {
                AiupError::Other(format!("Could not read installed tools. {err}"))
            })? else {
                continue;
            };
            let mut seen_err_channels = BTreeSet::new();
            for (channel, error) in read_errors {
                if !seen_err_channels.insert(channel.clone()) {
                    continue;
                }
                let failure = provider_failures.entry(channel).or_insert_with(|| ProviderFailure {
                    catalog_count: 0,
                    extras_failed: false,
                    system_failed: false,
                    error: sanitize_and_redact(&error),
                });
                if !installed_any {
                    failure.catalog_count += 1;
                }
            }
            if let Some(item) = item {
                catalog.push((index, item));
            }
        }
        catalog.sort_by_key(|(index, _)| *index);
        Ok::<_, AiupError>((
            catalog.into_iter().map(|(_, item)| item).collect::<Vec<_>>(),
            provider_failures,
        ))
    };
    let (catalog, (packages, extra_errors, _)) = tokio::join!(catalog_fut, packages_fut);
    let (mut items, mut provider_failures) = catalog?;
    for (manager, error) in extra_errors {
        let failure = provider_failures.entry(manager).or_insert_with(|| ProviderFailure {
            catalog_count: 0,
            extras_failed: false,
            system_failed: false,
            error,
        });
        failure.extras_failed = true;
    }
    items.extend(packages.into_iter().map(|(target, installed)| DiscoveredItem {
        target,
        installed: Some(installed),
        migrate_from: Vec::new(),
        settled_override: None,
    }));
    Ok((items, provider_failures))
}

enum PlanWork {
    Direct {
        target: Target,
        installed: Option<Installed>,
        migrate_from: Vec<(Target, Installed)>,
    },
    CatalogLookup {
        id: String,
    },
}

fn job_dedup_key(target: &Target) -> (String, String) {
    if !target.channel.is_empty() && !target.is_system && !target.is_bulk {
        let norm = canonical_package_key(&target.channel, &target.spec);
        if !norm.is_empty() {
            return (target.channel.clone(), norm);
        }
    }
    (String::new(), target.id.clone())
}

pub async fn build_plan(ctx: &EngineContext, req: &RunRequest) -> Result<Vec<PlannedJob>> {
    let mut plan_ctx = ctx.clone();
    if req.events_jsonl || req.json {
        plan_ctx.provider_ctx.interactive = false;
    }
    let ctx = &plan_ctx;
    let mut settled_jobs: Vec<(usize, PlannedJob)> = Vec::new();
    let mut plan_queue: Vec<(usize, PlanWork)> = Vec::new();
    let mut next_seq: usize = 0;
    let push_settled = |job: PlannedJob, seq: &mut usize, list: &mut Vec<(usize, PlannedJob)>| {
        list.push((*seq, job));
        *seq += 1;
    };

    let platform = ctx.provider_ctx.platform;
    let plain = req.tools.is_empty() && matches!(req.mode.as_str(), "" | "update" | "full" | "core");
    let explicit_system = req.system_only || req.mode == "system";
    let system_targets: BTreeSet<_> = req
        .tools
        .iter()
        .filter_map(|id| id.strip_prefix("system:"))
        .collect();
    for &manager in &system_targets {
        if !SYSTEM_ORDER.contains(&manager) {
            let target = Target {
                id: format!("system:{manager}"),
                channel: manager.to_owned(),
                spec: manager.to_owned(),
                label: manager.to_owned(),
                is_system: true,
                ..Target::default()
            };
            push_settled(
                settled(target, None, "failed", "Unknown system manager.".into()),
                &mut next_seq,
                &mut settled_jobs,
            );
        }
    }

    let (inventory, mut provider_failures) = if plain {
        discover_inventory(ctx, true, |_| true, |_| true).await?
    } else if req.mode == "npm-update" {
        discover_inventory(
            ctx,
            false,
            |entry| {
                entry.id == "npm"
                    || entry_targets(entry, platform)
                        .iter()
                        .any(|target| target.channel == "npm")
            },
            |manager| manager == "npm",
        )
        .await?
    } else if explicit_system || !system_targets.is_empty() {
        discover_inventory(
            ctx,
            false,
            |entry| {
                entry.id.to_ascii_lowercase().contains("tailscale")
                    || entry_targets(entry, platform).iter().any(transport)
            },
            |manager| {
                is_system_manager(manager)
                    && (system_targets.is_empty() || system_targets.contains(manager))
            },
        )
        .await?
    } else {
        (Vec::new(), BTreeMap::new())
    };

    let transport_managers: BTreeSet<String> = inventory
        .iter()
        .flat_map(|item| {
            std::iter::once(&item.target).chain(item.migrate_from.iter().map(|(old, _)| old))
        })
        .filter(|target| transport(target))
        .map(|target| target.channel.clone())
        .collect();
    let system_allowed = explicit_system || !system_targets.is_empty() || match ctx.prefs.system.as_str() {
        "auto" => true,
        "ask" => req.yes || (plain && ctx.provider_ctx.interactive && !ctx.provider_ctx.dry_run
            && !req.events_jsonl && !req.json
            && super::confirm("Apply system updates? [y/N] ")?),
        _ => false,
    };
    let mut coverage = BTreeSet::new();
    let mut eligible_system_managers = BTreeSet::new();
    if (plain || explicit_system || !system_targets.is_empty()) && system_allowed {
        for &manager in SYSTEM_ORDER {
            let explicitly_targeted = system_targets.contains(manager);
            if !system_targets.is_empty() && !explicitly_targeted {
                continue;
            }
            let id = format!("system:{manager}");
            let Some(target) = direct_target(&id) else { continue };
            if manager == "mas" && ctx.prefs.mas != "auto" {
                if explicitly_targeted {
                    let (state, note) = if ctx.prefs.mas == "off" {
                        ("skipped", "Disabled by preference.")
                    } else {
                        ("deferred", "Report-only preference.")
                    };
                    push_settled(
                        settled(target, None, state, note.into()),
                        &mut next_seq,
                        &mut settled_jobs,
                    );
                }
                continue;
            }
            if manager == "fwupd" && !explicit_system && !explicitly_targeted
                && ctx.prefs.extras_mode(manager) != "auto"
            {
                continue;
            }
            if let Some(note) = system_hold_reason(ctx, manager) {
                push_settled(settled(target, None, "skipped", note), &mut next_seq, &mut settled_jobs);
                continue;
            }
            let Some(provider) = ctx.registry.get(manager) else {
                if explicitly_targeted {
                    push_settled(
                        settled(target, None, "skipped", "The package manager is unavailable.".into()),
                        &mut next_seq,
                        &mut settled_jobs,
                    );
                }
                continue;
            };
            if !provider_available(&ctx.provider_ctx, provider.as_ref()).await {
                if explicitly_targeted {
                    push_settled(
                        settled(target, None, "skipped", "The package manager is unavailable.".into()),
                        &mut next_seq,
                        &mut settled_jobs,
                    );
                }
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
                            push_settled(
                                settled(action.target, None, result, error.to_string()),
                                &mut next_seq,
                                &mut settled_jobs,
                            );
                            continue;
                        }
                        if !action.steps.is_empty() && action.result.is_empty() {
                            coverage.insert(manager.to_owned());
                        }
                    }
                    eligible_system_managers.insert(manager.to_owned());
                    if action.steps.is_empty() && action.result.is_empty() {
                        action.result = "unchanged".into();
                    }
                    push_settled(
                        PlannedJob { action, installed: None, latest: None, system_manager: None },
                        &mut next_seq,
                        &mut settled_jobs,
                    );
                }
                Ok(None) => {
                    eligible_system_managers.insert(manager.to_owned());
                }
                Err(err) => {
                    let failure = provider_failures
                        .entry(manager.to_owned())
                        .or_insert_with(|| ProviderFailure {
                            catalog_count: 0,
                            extras_failed: false,
                            system_failed: false,
                            error: sanitize_and_redact(&err.to_string()),
                        });
                    failure.system_failed = true;
                }
            }
        }
    }

    let failed_channels: BTreeSet<String> = provider_failures.keys().cloned().collect();
    for (channel, failure) in provider_failures {
        let relevant = if plain {
            true
        } else if req.mode == "npm-update" {
            channel == "npm"
        } else if !system_targets.is_empty() {
            system_targets.contains(channel.as_str())
        } else if explicit_system {
            is_system_manager(&channel)
        } else {
            false
        };
        if !relevant {
            continue;
        }
        let mut parts = Vec::new();
        if failure.catalog_count == 1 {
            parts.push("1 catalog tool".to_owned());
        } else if failure.catalog_count > 1 {
            parts.push(format!("{} catalog tools", failure.catalog_count));
        }
        if failure.extras_failed {
            parts.push("extra packages".to_owned());
        }
        if failure.system_failed {
            parts.push("system updates".to_owned());
        }
        let scope = if parts.is_empty() {
            format!("Could not read {channel} inventory.")
        } else {
            format!("Could not check {}.", join_prose(&parts))
        };
        let preferred_id = format!("system:{channel}");
        let system_job_result = settled_jobs
            .iter()
            .find(|(_, job)| job.action.target.id == preferred_id)
            .map(|(_, job)| job.action.result.as_str());
        if system_job_result == Some("deferred") && !failure.system_failed {
            continue;
        }
        let has_system_job = system_job_result.is_some();
        let id = if has_system_job {
            format!("provider:{channel}")
        } else {
            preferred_id
        };
        let is_sys = !has_system_job && is_system_manager(&channel);
        let target = Target {
            id,
            channel: channel.clone(),
            spec: if is_sys { channel.clone() } else { String::new() },
            label: channel.clone(),
            is_system: is_sys,
            ..Target::default()
        };
        let installed = (!is_sys).then(|| Installed {
            version: "unknown".into(),
            channel,
            ..Installed::default()
        });
        let state = if failure.system_failed { "failed" } else { "unverified" };
        push_settled(
            settled(target, installed, state, format!("{scope} {}", failure.error)),
            &mut next_seq,
            &mut settled_jobs,
        );
    }

    let mut queued_ids = BTreeSet::new();
    let mut queued_channels = BTreeSet::new();
    let push_plan = |target: Target,
                         installed: Option<Installed>,
                         migrate_from: Vec<(Target, Installed)>,
                         seq: &mut usize,
                         queue: &mut Vec<(usize, PlanWork)>,
                         ids: &mut BTreeSet<String>,
                         channels: &mut BTreeSet<String>| {
        ids.insert(target.id.clone());
        channels.insert(target.channel.clone());
        queue.push((
            *seq,
            PlanWork::Direct {
                target,
                installed,
                migrate_from,
            },
        ));
        *seq += 1;
    };

    if plain || explicit_system || !system_targets.is_empty() || req.mode == "npm-update" {
        let mut bulk = BTreeMap::<String, Vec<(Target, Installed)>>::new();
        for item in inventory {
            let DiscoveredItem {
                target,
                installed,
                migrate_from,
                settled_override,
            } = item;
            if let Some((state, note)) = settled_override {
                queued_ids.insert(target.id.clone());
                queued_channels.insert(target.channel.clone());
                let system_hold = if plain { system_hold_reason(ctx, &target.channel) } else { None };
                let (state, note) = target_policy_reason(&ctx.prefs, &ctx.catalog, platform, &target)
                    .or_else(|| {
                        migrate_from
                            .iter()
                            .find_map(|(old, _)| target_policy_reason(&ctx.prefs, &ctx.catalog, platform, old))
                    })
                    .or(system_hold)
                    .map_or((state, note), |reason| ("skipped", reason));
                push_settled(
                    settled(target, installed, state, note),
                    &mut next_seq,
                    &mut settled_jobs,
                );
                continue;
            }
            if explicit_system || !system_targets.is_empty() {
                if !transport(&target) || !eligible_system_managers.contains(&target.channel) {
                    continue;
                }
            }
            if req.mode == "npm-update" && target.channel != "npm" && target.id != "npm" {
                continue;
            }
            if plain {
                let direct_hold = target_policy_reason(&ctx.prefs, &ctx.catalog, platform, &target)
                    .or_else(|| {
                        migrate_from
                            .iter()
                            .find_map(|(old, _)| target_policy_reason(&ctx.prefs, &ctx.catalog, platform, old))
                    });
                let system_hold = system_hold_reason(ctx, &target.channel);
                if let Some(reason) = direct_hold.as_ref().or(system_hold.as_ref()).cloned() {
                    let show_row = !target.id.starts_with("pkg:")
                        || transport(&target)
                        || (direct_hold.is_some()
                            && (automatic_extras(&target.channel) || coverage.contains(&target.channel)));
                    if show_row {
                        let display_inst = installed.or_else(|| {
                            let default_channel = ctx
                                .catalog
                                .get(&target.id)
                                .map(|entry| default_provider_channel(entry, platform))
                                .unwrap_or_default();
                            best_copy(&migrate_from, &default_channel)
                                .or_else(|| migrate_from.first())
                                .map(|(_, inst)| inst.clone())
                        });
                        queued_ids.insert(target.id.clone());
                        queued_channels.insert(target.channel.clone());
                        push_settled(
                            settled(target, display_inst, "skipped", reason),
                            &mut next_seq,
                            &mut settled_jobs,
                        );
                    }
                    continue;
                }
            }
            if plain
                && !system_allowed
                && migrate_from.is_empty()
                && is_system_manager(&target.channel)
                && !transport(&target)
            {
                if !target.id.starts_with("pkg:") {
                    queued_ids.insert(target.id.clone());
                    queued_channels.insert(target.channel.clone());
                    push_settled(
                        settled(target, installed, "deferred", "System upgrades are disabled for this run.".into()),
                        &mut next_seq,
                        &mut settled_jobs,
                    );
                }
                continue;
            }
            if package_id(&target.id).is_some()
                && !automatic_extras(&target.channel) && !coverage.contains(&target.channel) && !transport(&target)
            {
                continue;
            }
            if BULK_MANAGERS.contains(&target.channel.as_str())
                && package_id(&target.id).is_some()
                && migrate_from.is_empty()
            {
                if let Some(installed) = installed {
                    bulk.entry(target.channel.clone()).or_default().push((target, installed));
                }
            } else {
                push_plan(
                    target,
                    installed,
                    migrate_from,
                    &mut next_seq,
                    &mut plan_queue,
                    &mut queued_ids,
                    &mut queued_channels,
                );
            }
        }
        for (manager, members) in bulk {
            // A bulk update cannot honor a hold or exclusion on an individual item.
            if bulk_hold(ctx, &manager)
                || members
                    .iter()
                    .any(|(target, _)| target_policy_reason(&ctx.prefs, &ctx.catalog, platform, target).is_some())
            {
                for (target, installed) in members {
                    push_plan(
                        target,
                        Some(installed),
                        Vec::new(),
                        &mut next_seq,
                        &mut plan_queue,
                        &mut queued_ids,
                        &mut queued_channels,
                    );
                }
            } else {
                push_plan(
                    package_target(&manager, "*"),
                    None,
                    Vec::new(),
                    &mut next_seq,
                    &mut plan_queue,
                    &mut queued_ids,
                    &mut queued_channels,
                );
            }
        }
        if plain {
            for manager in ["rustup", "vscode-ext"] {
                if !queued_channels.contains(manager)
                    && !failed_channels.contains(manager)
                    && !bulk_hold(ctx, manager)
                    && ctx.prefs.extras_mode(manager) != "off"
                {
                    if let Some(provider) = ctx.registry.get(manager) {
                        if provider_available(&ctx.provider_ctx, provider.as_ref()).await {
                            push_plan(
                                package_target(manager, "*"),
                                None,
                                Vec::new(),
                                &mut next_seq,
                                &mut plan_queue,
                                &mut queued_ids,
                                &mut queued_channels,
                            );
                        }
                    }
                }
            }
        }
        if plain && ctx.prefs.recipes == "on" {
            match crate::catalog::load_recipes(&ctx.paths, platform, true) {
                Ok(entries) => {
                    for entry in entries {
                        if let Some(recipe) = entry.recipe {
                            if let Some(target) = direct_target(&recipe.item_id()) {
                                push_plan(
                                    target,
                                    None,
                                    Vec::new(),
                                    &mut next_seq,
                                    &mut plan_queue,
                                    &mut queued_ids,
                                    &mut queued_channels,
                                );
                            }
                        }
                    }
                }
                Err(err) => {
                    let target = Target { id: "recipes".into(), channel: "recipe".into(), ..Target::default() };
                    push_settled(settled(target, None, "failed", err.to_string()), &mut next_seq, &mut settled_jobs);
                }
            }
        }
    }

    let mut seen = BTreeSet::new();
    for name in &req.tools {
        let id = ctx.catalog.resolve_id(name).unwrap_or(name);
        if id.starts_with("system:") || !seen.insert(id) || queued_ids.contains(id) {
            continue;
        }
        if id == "recipes" {
            if ctx.prefs.recipes == "off" {
                let target = Target { id: "recipes".into(), channel: "recipe".into(), ..Target::default() };
                push_settled(
                    settled(target, None, "skipped", "Disabled by preference.".into()),
                    &mut next_seq,
                    &mut settled_jobs,
                );
                continue;
            }
            match crate::catalog::load_recipes(&ctx.paths, platform, true) {
                Ok(entries) => {
                    for entry in entries {
                        if let Some(recipe) = entry.recipe {
                            if let Some(target) = direct_target(&recipe.item_id()) {
                                push_plan(
                                    target,
                                    None,
                                    Vec::new(),
                                    &mut next_seq,
                                    &mut plan_queue,
                                    &mut queued_ids,
                                    &mut queued_channels,
                                );
                            }
                        }
                    }
                }
                Err(err) => {
                    let target = Target { id: "recipes".into(), channel: "recipe".into(), ..Target::default() };
                    push_settled(settled(target, None, "failed", err.to_string()), &mut next_seq, &mut settled_jobs);
                }
            }
            continue;
        }
        if ctx.catalog.get(id).is_some() {
            queued_ids.insert(id.to_owned());
            plan_queue.push((next_seq, PlanWork::CatalogLookup { id: id.to_owned() }));
            next_seq += 1;
        } else if let Some(target) = direct_target(id) {
            push_plan(
                target,
                None,
                Vec::new(),
                &mut next_seq,
                &mut plan_queue,
                &mut queued_ids,
                &mut queued_channels,
            );
        } else {
            push_settled(
                settled(
                    Target { id: id.to_owned(), ..Target::default() },
                    None,
                    "failed",
                    "Unknown tool.".into(),
                ),
                &mut next_seq,
                &mut settled_jobs,
            );
        }
    }

    if !plan_queue.is_empty() {
        let permits = Arc::new(Semaphore::new(ctx.config.http_check_workers.max(1)));
        let ctx_arc = Arc::new(ctx.clone());
        let req_arc = Arc::new(req.clone());
        let coverage_arc = Arc::new(coverage);
        let mut tasks = JoinSet::new();
        for (seq, work) in plan_queue {
            let (ctx, req, coverage, permits) = (
                Arc::clone(&ctx_arc),
                Arc::clone(&req_arc),
                Arc::clone(&coverage_arc),
                Arc::clone(&permits),
            );
            tasks.spawn(async move {
                let _permit = permits.acquire().await.ok()?;
                let job = match work {
                    PlanWork::Direct { target, installed, migrate_from } => {
                        plan_one(&ctx, &req, target, installed, migrate_from, &coverage).await
                    }
                    PlanWork::CatalogLookup { id } => {
                        plan_catalog_tool(&ctx, &req, &id, &coverage).await
                    }
                };
                Some((seq, job))
            });
        }
        while let Some(task) = tasks.join_next().await {
            if let Some(planned) = task.map_err(|err| AiupError::Other(format!("Planning stopped. {err}")))? {
                settled_jobs.push(planned);
            }
        }
    }

    settled_jobs.sort_by_key(|(seq, _)| *seq);
    let mut jobs: Vec<PlannedJob> = settled_jobs.into_iter().map(|(_, job)| job).collect();
    let mut unique_ids = BTreeSet::new();
    let mut unique_keys = BTreeSet::new();
    jobs.retain(|job| {
        let id_ok = unique_ids.insert(job.action.target.id.clone());
        let key_ok = unique_keys.insert(job_dedup_key(&job.action.target));
        id_ok && key_ok
    });
    jobs.sort_by_key(|job| order(&job.action));
    Ok(jobs)
}

async fn plan_catalog_tool(
    ctx: &EngineContext,
    req: &RunRequest,
    id: &str,
    coverage: &BTreeSet<String>,
) -> PlannedJob {
    let Some(entry) = ctx.catalog.get(id) else {
        return settled(
            Target { id: id.to_owned(), ..Target::default() },
            None,
            "failed",
            "Unknown tool.".into(),
        );
    };
    let platform = ctx.provider_ctx.platform;
    let resolution = resolve_channel(ctx, entry).await;
    let default_channel = default_provider_channel(entry, platform);
    let explicit_pick = ctx.channels.picks.contains_key(&entry.id);
    let best_installed = best_copy(&resolution.copies, &default_channel)
        .map(|(_, installed)| installed.clone());
    let pick_best_copy = |mut copies: Vec<(Target, Installed)>| -> Option<(Target, Installed)> {
        if copies.is_empty() {
            return None;
        }
        let best_pos = best_copy(&copies, &default_channel)
            .and_then(|best| copies.iter().position(|(target, _)| target == &best.0))
            .unwrap_or(0);
        Some(copies.swap_remove(best_pos))
    };

    if matches!(req.mode.as_str(), "remove" | "uninstall") {
        if let (Some(target), Some(installed)) = (&resolution.target, &resolution.installed) {
            return plan_one(ctx, req, target.clone(), Some(installed.clone()), Vec::new(), coverage).await;
        }
        if let Some((copy_target, copy_installed)) = pick_best_copy(resolution.copies) {
            return plan_one(ctx, req, copy_target, Some(copy_installed), Vec::new(), coverage).await;
        }
        if let Some(target) = resolution.target {
            return plan_one(ctx, req, target, None, Vec::new(), coverage).await;
        }
        let target = Target { id: id.to_owned(), ..Target::default() };
        let note = if resolution.note.is_empty() {
            "No available channel on this platform.".into()
        } else {
            resolution.note
        };
        return settled(target, None, "skipped", note);
    }

    let Some(target) = resolution.target else {
        let target = Target { id: id.to_owned(), ..Target::default() };
        if let Some(reason) = target_policy_reason(&ctx.prefs, &ctx.catalog, platform, &target)
            .or_else(|| {
                resolution
                    .copies
                    .iter()
                    .find_map(|(old, _)| target_policy_reason(&ctx.prefs, &ctx.catalog, platform, old))
            })
        {
            return settled(target, best_installed, "skipped", reason);
        }
        let note = if resolution.note.is_empty() {
            "No available channel on this platform.".into()
        } else {
            resolution.note
        };
        return settled(target, best_installed, "skipped", note);
    };
    if resolution.installed.is_none() && !resolution.note.is_empty() {
        if let Some(reason) = target_policy_reason(&ctx.prefs, &ctx.catalog, platform, &target)
            .or_else(|| {
                resolution
                    .copies
                    .iter()
                    .find_map(|(old, _)| target_policy_reason(&ctx.prefs, &ctx.catalog, platform, old))
            })
        {
            return settled(target, best_installed, "skipped", reason);
        }
        return settled(target, best_installed, "unverified", resolution.note);
    }
    if resolution.installed.is_none() && !resolution.copies.is_empty() {
        if req.mode == "import" || !explicit_pick {
            let (old_target, old_installed) = pick_best_copy(resolution.copies).unwrap();
            return plan_one(ctx, req, old_target, Some(old_installed), Vec::new(), coverage).await;
        }
        return plan_one(ctx, req, target, None, resolution.copies, coverage).await;
    }
    plan_one(ctx, req, target, resolution.installed, Vec::new(), coverage).await
}

fn settled(target: Target, installed: Option<Installed>, result: &str, note: String) -> PlannedJob {
    let mut action = empty_action(&target, "update", note, Some(result));
    action.lane = lane(&target);
    PlannedJob { action, installed, latest: None, system_manager: None }
}

fn held_manager_specs(ctx: &EngineContext, manager: &str) -> Vec<String> {
    let platform = ctx.provider_ctx.platform;
    let mut specs = BTreeSet::new();
    let mut push_spec = |raw: &str| {
        let token = raw.split_whitespace().next().unwrap_or(raw).trim();
        let name = match manager {
            "pacman" | "aur" => token.rsplit('/').next().unwrap_or(token),
            _ => token,
        };
        if valid_package(name) && !name.contains(',') {
            specs.insert(name.to_owned());
        }
    };
    for id in ctx.prefs.excluded.iter().chain(ctx.prefs.holds.keys()) {
        if ctx.prefs.policy_reason(id).is_none() {
            continue;
        }
        if let Some((pkg_manager, name)) = package_id(id) {
            if pkg_manager == manager && name != "*" {
                push_spec(name);
            }
        } else if let Some(entry) = ctx.catalog.get(id) {
            for target in entry_targets(entry, platform) {
                if target.channel == manager {
                    push_spec(&target.spec);
                }
            }
        }
    }
    specs.into_iter().collect()
}

async fn reserve_transport(ctx: &EngineContext, action: &mut Action, installed: bool) -> Result<()> {
    let manager = action.target.channel.as_str();
    let has_hold = bulk_hold(ctx, manager);
    let manager_held = ctx.prefs.policy_reason(manager).is_some() && ctx.catalog.get(manager).is_none();
    if manager == "winget" {
        if !has_hold {
            return Ok(());
        }
        if manager_held {
            return Err(AiupError::PlatformUnsupported(
                "Cannot exclude held winget packages from a blanket system upgrade.".into(),
            ));
        }
        let platform = ctx.provider_ctx.platform;
        let mut kept_steps = Vec::with_capacity(action.steps.len());
        let mut removed_any = false;
        let mut saw_ids = false;
        for mut step in std::mem::take(&mut action.steps) {
            if let Some(raw_ids) = step.env.get("AIUP_WINGET_IDS").cloned() {
                saw_ids = true;
                let mut step_kept = Vec::new();
                for id in raw_ids.lines().map(str::trim).filter(|id| !id.is_empty()) {
                    let target = package_target("winget", id);
                    if target_policy_reason(&ctx.prefs, &ctx.catalog, platform, &target).is_some() {
                        removed_any = true;
                    } else {
                        step_kept.push(id.to_owned());
                    }
                }
                if !step_kept.is_empty() {
                    step.env.insert("AIUP_WINGET_IDS".into(), step_kept.join("\n"));
                    step.description = format!("Upgrade {} Winget packages individually", step_kept.len());
                    kept_steps.push(step);
                }
            } else if let Some(id) = step
                .args
                .windows(2)
                .find_map(|pair| (pair[0] == "--id").then_some(pair[1].as_str()))
            {
                saw_ids = true;
                let target = package_target("winget", id);
                if target_policy_reason(&ctx.prefs, &ctx.catalog, platform, &target).is_some() {
                    removed_any = true;
                } else {
                    kept_steps.push(step);
                }
            } else {
                kept_steps.push(step);
            }
        }
        action.steps = kept_steps;
        if !saw_ids {
            return Err(AiupError::PlatformUnsupported(
                "Cannot exclude held winget packages from a blanket system upgrade.".into(),
            ));
        }
        if removed_any && action.steps.is_empty() {
            action.result = "skipped".into();
            if action.note.is_empty() {
                action.note = "All available Winget updates are held or excluded.".into();
            }
        }
        return Ok(());
    }
    if manager == "pacman" && action.steps.iter().any(|step| step.program != "pacman") {
        let check_transport = ctx.provider_ctx.is_ssh() || ctx.provider_ctx.fleet_coordinator;
        if check_transport || has_hold {
            if manager_held {
                return Err(AiupError::PlatformUnsupported(
                    "Omarchy's whole-system updater cannot skip held or excluded packages.".into(),
                ));
            }
            let Some(provider) = ctx.registry.get(manager) else { return Ok(()) };
            let updates = provider.outdated(&ctx.provider_ctx).await;
            if check_transport {
                let tailscale_pending = updates.as_ref().map_or(true, |updates| {
                    updates.keys().any(|name| transport(&package_target(manager, name)))
                });
                if tailscale_pending {
                    return Err(AiupError::PlatformUnsupported(
                        "Omarchy's whole-system updater cannot reserve Tailscale for the final stage.".into(),
                    ));
                }
            }
            if has_hold {
                let held_pending = updates.as_ref().map_or(true, |updates| {
                    updates.keys().any(|name| {
                        let target = package_target(manager, name);
                        target_policy_reason(&ctx.prefs, &ctx.catalog, ctx.provider_ctx.platform, &target).is_some()
                    })
                });
                if held_pending {
                    return Err(AiupError::PlatformUnsupported(
                        "Omarchy's whole-system updater cannot skip held or excluded packages.".into(),
                    ));
                }
            }
        }
        return Ok(());
    }
    if !installed && !has_hold {
        return Ok(());
    }
    if manager_held {
        return Err(AiupError::PlatformUnsupported(format!(
            "Cannot safely exclude held {manager} items from a blanket system upgrade."
        )));
    }
    if matches!(manager, "pacman" | "dnf" | "aur") {
        let mut excludes = Vec::new();
        if installed {
            excludes.push("tailscale*".to_owned());
        }
        if has_hold {
            let held_specs = held_manager_specs(ctx, manager);
            if held_specs.is_empty() {
                return Err(AiupError::PlatformUnsupported(format!(
                    "Cannot safely exclude held {manager} items from a blanket system upgrade."
                )));
            }
            excludes.extend(held_specs);
        }
        excludes.sort();
        excludes.dedup();
        if !excludes.is_empty() {
            let joined = excludes.join(",");
            for step in &mut action.steps {
                match manager {
                    "pacman" => step.args.extend(["--ignore".into(), joined.clone()]),
                    "aur" if step.args.iter().any(|arg| arg == "-Sua") => {
                        step.args.extend(["--ignore".into(), joined.clone()]);
                    }
                    "dnf" => step.args.push(format!("--exclude={joined}")),
                    _ => {}
                }
            }
        }
        if matches!(manager, "pacman" | "dnf")
            || (manager == "aur" && action.steps.iter().all(|step| step.args.iter().any(|arg| arg == "--ignore")))
        {
            return Ok(());
        }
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
        if transport(&target)
            || target_policy_reason(&ctx.prefs, &ctx.catalog, ctx.provider_ctx.platform, &target).is_some()
        {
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
    let alias_prefix = match manager {
        "brew-cask" => Some("bc:"),
        "brew" => Some("bf:"),
        "mas" => Some("mas:"),
        _ => None,
    };
    let platform = ctx.provider_ctx.platform;
    ctx.prefs.excluded.iter().chain(ctx.prefs.holds.keys()).any(|id| {
        if ctx.prefs.policy_reason(id).is_none() {
            return false;
        }
        id.as_str() == manager
            || id.starts_with(&prefix)
            || alias_prefix.is_some_and(|alias| id.starts_with(alias))
            || ctx.catalog.get(id).is_some_and(|entry| {
                entry_targets(entry, platform)
                    .iter()
                    .any(|target| target.channel == manager)
            })
    })
}

fn distinct_old_channels<'a>(
    migrate_from: &'a [(Target, Installed)],
    current_channel: &str,
) -> Vec<&'a str> {
    let mut seen = BTreeSet::new();
    let mut channels = Vec::new();
    for (old_target, _) in migrate_from {
        if old_target.channel != current_channel && seen.insert(old_target.channel.as_str()) {
            channels.push(old_target.channel.as_str());
        }
    }
    channels
}

async fn plan_one(
    ctx: &EngineContext,
    req: &RunRequest,
    target: Target,
    mut installed: Option<Installed>,
    migrate_from: Vec<(Target, Installed)>,
    coverage: &BTreeSet<String>,
) -> PlannedJob {
    let platform = ctx.provider_ctx.platform;
    let migrating = !migrate_from.is_empty()
        && !matches!(req.mode.as_str(), "remove" | "uninstall" | "import");
    let default_channel = ctx
        .catalog
        .get(&target.id)
        .map(|entry| default_provider_channel(entry, platform))
        .unwrap_or_default();
    let display_installed = |current: Option<Installed>| {
        current.or_else(|| {
            best_copy(&migrate_from, &default_channel)
                .or_else(|| migrate_from.first())
                .map(|(_, inst)| inst.clone())
        })
    };
    let result = |installed, state, note| settled(target.clone(), installed, state, note);
    if (transport(&target) || migrate_from.iter().any(|(old, _)| transport(old)))
        && req.defer_transport_last
        && ctx.provider_ctx.fleet_coordinator
    {
        return result(
            display_installed(installed),
            "deferred",
            "Deferred until remote hosts finish.".into(),
        );
    }
    if let Some(note) = target_policy_reason(&ctx.prefs, &ctx.catalog, platform, &target)
        .or_else(|| {
            migrate_from
                .iter()
                .find_map(|(old, _)| target_policy_reason(&ctx.prefs, &ctx.catalog, platform, old))
        })
    {
        return result(display_installed(installed), "skipped", note);
    }
    if target.is_bulk && bulk_hold(ctx, &target.channel) {
        return result(installed, "skipped", "An individual item is held or excluded.".into());
    }
    let package_mode = ctx.prefs.extras_mode(&target.channel);
    if (target.channel == "recipe" && ctx.prefs.recipes == "off")
        || (target.channel == "mas" && ctx.prefs.mas == "off")
        || (target.id.starts_with("pkg:") && package_mode == "off")
    {
        return result(display_installed(installed), "skipped", "Disabled by preference.".into());
    }
    let no_install = req.no_install || match req.mode.as_str() {
        "retry" => false,
        "resume" | "update" | "npm-update" => true,
        _ => req.tools.is_empty(),
    };
    let Some(provider) = ctx.registry.get(&target.channel) else {
        return result(display_installed(installed), "skipped", "No provider for this platform.".into());
    };
    if !provider_available(&ctx.provider_ctx, provider.as_ref()).await {
        return result(display_installed(installed), "skipped", "The package manager is unavailable.".into());
    }
    let is_cask = target.channel == "brew-cask";
    if !migrating && installed.as_ref().is_none_or(|before| is_cask && before.detail.is_empty()) {
        match provider.installed(&ctx.provider_ctx, &target).await {
            Ok(value) => installed = value,
            Err(error) => return result(None, "unverified", error.to_string()),
        }
    }
    let kind = if migrating {
        if no_install || target.id.starts_with("usr:") {
            let old_channels = distinct_old_channels(&migrate_from, &target.channel);
            let note = if old_channels.is_empty() {
                "Not installed.".into()
            } else {
                format!(
                    "Channel {} is not installed (installed on {}). Run aiup only {} to install it.",
                    target.channel,
                    old_channels.join(", "),
                    target.id,
                )
            };
            return result(display_installed(installed), "skipped", note);
        }
        "migrate"
    } else {
        match (req.mode.as_str(), installed.is_some()) {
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
        }
    };
    if kind == "update" && coverage.contains(&target.channel) && !transport(&target) {
        let mut job = result(installed, "", String::new());
        job.action.system_covered = true;
        job.system_manager = Some(target.channel);
        return job;
    }

    let latest = if matches!(kind, "update" | "migrate") && !target.is_bulk {
        provider.latest(&ctx.provider_ctx, &target).await.ok().flatten()
    } else {
        None
    };
    if (target.id.starts_with("pkg:") && package_mode == "report")
        || (target.channel == "mas" && ctx.prefs.mas == "report")
    {
        let mut job = result(display_installed(installed), "deferred", "Report-only preference.".into());
        job.latest = latest;
        return job;
    }
    if kind == "update" && !ctx.provider_ctx.force && (is_cask || !transport(&target)) {
        if let (Some(before), Some(latest)) = (&installed, &latest) {
            let record = before.detail.strip_prefix("Homebrew record:").unwrap_or_default().trim();
            let cask_record_is_stale = is_cask
                && (record.is_empty() || version_is_greater(&latest.version, record));
            let is_newer = if is_cask {
                version_is_greater(&latest.version, &before.version)
            } else {
                channel_vercmp(&target.channel, &latest.version, &before.version) == Ordering::Greater
            };
            if !cask_record_is_stale && !before.version.is_empty() && !latest.version.is_empty()
                && !is_newer
            {
                return result(installed, "unchanged", String::new());
            }
        }
    }

    if kind == "update" && !target.is_bulk && !target.is_system {
        if let Some(path) = ctx.prefs.updater(&target.id) {
            let Some(step) = own_updater_step(&target.id, path) else {
                let note = format!("The updater set for {} can't run: {path}. Fix it with aiup settings updater.", target.id);
                return result(installed, "deferred", note);
            };
            // It may wait a long time for a safe moment, so it gets a lane of its own.
            let own_lane = if transport(&target) {
                ExecutionLane::TransportLast
            } else {
                ExecutionLane::User(format!("updater:{}", target.id))
            };
            let action = single_step_action(&target, kind, step, own_lane);
            return PlannedJob { action, installed, latest, system_manager: None };
        }
    }

    if kind == "migrate" {
        let before_installed = display_installed(installed);
        return match provider.install(&ctx.provider_ctx, &target).await {
            Ok(mut action) => {
                action.target = target;
                action.lane = lane(&action.target);
                if !action.steps.is_empty() && action.result.is_empty() {
                    action.kind = "migrate".into();
                    let mut notes = Vec::new();
                    if !action.note.is_empty() {
                        notes.push(action.note.clone());
                    }
                    for old_channel in distinct_old_channels(&migrate_from, &action.target.channel) {
                        notes.push(format!(
                            "Switch to {}. The old {} copy stays installed.",
                            action.target.channel, old_channel
                        ));
                    }
                    action.note = notes.join(" ");
                }
                PlannedJob {
                    action,
                    installed: before_installed,
                    latest,
                    system_manager: None,
                }
            }
            Err(err) => result(before_installed, "failed", err.to_string()),
        };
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
