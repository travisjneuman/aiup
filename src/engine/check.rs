//! Read-only installed version and pending system update checks.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, Semaphore};
use tokio::task::JoinSet;

use crate::error::{AiupError, Result};
use crate::model::{CatalogEntry, Installed, Latest, SystemUpdateSummary, Target};
use crate::net::parse_github_owner_repo;
use crate::paths::Paths;
use crate::platform::plist::read_app_info;
use crate::providers::OWNER_ORDER;
use crate::redact::sanitize_and_redact;
use crate::timeutil::unix_secs;
use crate::versions::{bundle_relation, channel_vercmp, upstream_version, version_cmp, version_is_greater};

use super::channels::{
    best_copy, cross_channel_hint, default_provider_channel, entry_targets, has_known_version,
    mark_channel_warm, provider_available, resolve_channel_with_errors,
};
use super::plan::{
    SYSTEM_ORDER, automatic_extras, canonical_package_key, direct_target, target_policy_reason,
    transport,
};
use super::prefs::{read_bounded, valid_package};
use super::report::{CHECK_SCHEMA, PLAN_SCHEMA, tally};
use super::{CheckReport, CheckRow, EngineContext};

const RELEASE_NOTES_TTL: u64 = 3600;
const RELEASE_NOTES_LIMIT: usize = 256;

#[derive(Clone, Deserialize, Serialize)]
struct ReleaseLink {
    saved: u64,
    version: String,
    url: String,
}

struct CheckOutcome {
    row: Option<CheckRow>,
    read_errors: Vec<(String, String)>,
    installed_any: bool,
}

struct ProviderFailure {
    catalog_count: usize,
    extras_failed: bool,
    system_failed: bool,
    error: String,
}

pub async fn run_check(
    ctx: &EngineContext,
    tools: &[String],
    include_system: bool,
    plan_mode: bool,
) -> Result<CheckReport> {
    let start = Instant::now();
    let ctx = Arc::new(ctx.clone());
    let mut report = CheckReport {
        schema: if plan_mode { PLAN_SCHEMA } else { CHECK_SCHEMA }.into(),
        mode: if plan_mode { "plan" } else { "check" }.into(),
        platform: ctx.provider_ctx.platform.to_string(),
        checked: true,
        ..CheckReport::default()
    };
    let work = check_work(&ctx, tools, include_system, plan_mode);
    let mut interrupt = std::pin::pin!(tokio::signal::ctrl_c());
    let mut work = std::pin::pin!(work);
    tokio::select! {
        signal = &mut interrupt => {
            signal?;
            report.interrupted = true;
            report.checked = false;
        }
        result = &mut work => {
            (report.tools, report.system_updates) = result?;
        }
    }
    report.duration = start.elapsed().as_secs();
    report.counts = tally(report.tools.iter().map(|row| row.result.as_str()));
    Ok(report)
}

pub(crate) async fn run_check_background(
    ctx: &EngineContext,
    tools: &[String],
) -> Result<CheckReport> {
    let start = Instant::now();
    let ctx = Arc::new(ctx.clone());
    let (rows, system_updates) = check_work(&ctx, tools, false, false).await?;
    let counts = tally(rows.iter().map(|row| row.result.as_str()));
    Ok(CheckReport {
        schema: CHECK_SCHEMA.into(),
        mode: "check".into(),
        platform: ctx.provider_ctx.platform.to_string(),
        duration: start.elapsed().as_secs(),
        interrupted: false,
        counts,
        checked: true,
        tools: rows,
        system_updates,
    })
}

async fn check_work(
    ctx: &Arc<EngineContext>,
    tools: &[String],
    include_system: bool,
    plan_mode: bool,
) -> Result<(Vec<CheckRow>, Vec<SystemUpdateSummary>)> {
    let cache_path = ctx.paths.release_notes_cache_file();
    let initial_links: BTreeMap<String, ReleaseLink> = if ctx.config.release_notes {
        read_bounded(&cache_path).ok().flatten()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
    } else {
        BTreeMap::new()
    };
    let links = Arc::new(Mutex::new((initial_links, false)));
    let http_permits = Arc::new(Semaphore::new(ctx.config.http_check_workers.max(1)));
    let subprocess_permits = Arc::new(Semaphore::new(ctx.config.check_workers.clamp(2, 6)));
    let explicit = !tools.is_empty();

    let requested_systems: BTreeSet<&str> = tools.iter()
        .filter_map(|name| name.strip_prefix("system:"))
        .collect();

    let mut tasks = JoinSet::new();
    let work: Vec<String> = if tools.is_empty() {
        let mut catalog: Vec<String> = ctx.catalog.all_for_platform(ctx.provider_ctx.platform)
            .into_iter()
            .map(|entry| entry.id.clone())
            .collect();
        if ctx.prefs.recipes == "on" {
            if let Ok(entries) = crate::catalog::load_recipes(&ctx.paths, ctx.provider_ctx.platform, true) {
                catalog.extend(entries.into_iter().filter_map(|entry| {
                    if entry.status != crate::catalog::RecipeStatus::Approved { return None; }
                    entry.recipe.map(|recipe| recipe.item_id())
                }));
            }
        }
        catalog
    } else {
        let mut seen = BTreeSet::new();
        tools.iter()
            .map(|name| ctx.catalog.resolve_id(name).unwrap_or(name))
            .filter(|id| !id.starts_with("system:") && seen.insert(*id))
            .map(str::to_owned)
            .collect()
    };

    for (index, id) in work.into_iter().enumerate() {
        let (ctx, permits, links) = (Arc::clone(ctx), Arc::clone(&http_permits), Arc::clone(&links));
        tasks.spawn(async move {
            let _permit = permits.acquire().await.ok()?;
            let outcome = check_one(&ctx, &id, None, explicit, plan_mode, &links).await?;
            Some((index, outcome))
        });
    }

    let extras_future = async {
        if !tools.is_empty() {
            return Ok::<_, AiupError>((Vec::new(), Vec::new()));
        }
        let (extra_targets, extra_errors) = automatic_extra_targets(ctx, &subprocess_permits).await;
        let mut extra_tasks = JoinSet::new();
        for (index, (target, installed)) in extra_targets.into_iter().enumerate() {
            let id = target.id.clone();
            let (ctx, permits, links) = (Arc::clone(ctx), Arc::clone(&http_permits), Arc::clone(&links));
            extra_tasks.spawn(async move {
                let _permit = permits.acquire().await.ok()?;
                let outcome = check_one(&ctx, &id, Some((target, installed)), false, plan_mode, &links).await?;
                Some((index, outcome))
            });
        }
        let mut rows = Vec::new();
        while let Some(task) = extra_tasks.join_next().await {
            if let Some((index, outcome)) =
                task.map_err(|err| AiupError::Other(format!("Version check stopped. {err}")))?
            {
                if let Some(row) = outcome.row {
                    rows.push((index, row));
                }
            }
        }
        rows.sort_by_key(|(index, _)| *index);
        Ok((rows.into_iter().map(|(_, row)| row).collect::<Vec<_>>(), extra_errors))
    };

    let system_future = async {
        if include_system {
            system_updates_with_permits(ctx, &subprocess_permits, None).await
        } else if !requested_systems.is_empty() {
            system_updates_with_permits(ctx, &subprocess_permits, Some(&requested_systems)).await
        } else {
            Vec::new()
        }
    };

    let catalog_future = async {
        let mut rows = Vec::new();
        let mut provider_failures = BTreeMap::<String, ProviderFailure>::new();
        while let Some(task) = tasks.join_next().await {
            let Some((index, outcome)) =
                task.map_err(|err| AiupError::Other(format!("Version check stopped. {err}")))?
            else {
                continue;
            };
            if !explicit {
                let mut seen_err_channels = BTreeSet::new();
                for (channel, error) in outcome.read_errors {
                    if !seen_err_channels.insert(channel.clone()) {
                        continue;
                    }
                    let entry = provider_failures.entry(channel).or_insert_with(|| ProviderFailure {
                        catalog_count: 0,
                        extras_failed: false,
                        system_failed: false,
                        error: sanitize_and_redact(&error),
                    });
                    if !outcome.installed_any {
                        entry.catalog_count += 1;
                    }
                }
            }
            if let Some(row) = outcome.row {
                rows.push((index, row));
            }
        }
        rows.sort_by_key(|(index, _)| *index);
        Ok::<_, AiupError>((rows.into_iter().map(|(_, row)| row).collect::<Vec<_>>(), provider_failures))
    };

    let (catalog_res, extras_res, system_updates) = tokio::join!(catalog_future, extras_future, system_future);
    let (mut final_rows, mut provider_failures) = catalog_res?;
    let (extra_rows, extra_errors) = extras_res?;
    final_rows.extend(extra_rows);

    for (channel, error) in extra_errors {
        let entry = provider_failures.entry(channel).or_insert_with(|| ProviderFailure {
            catalog_count: 0,
            extras_failed: false,
            system_failed: false,
            error,
        });
        entry.extras_failed = true;
    }

    let mut ok_system_updates = Vec::with_capacity(system_updates.len());
    for summary in system_updates {
        if summary.count == 0 && !summary.note.is_empty() {
            let entry = provider_failures.entry(summary.manager).or_insert_with(|| ProviderFailure {
                catalog_count: 0,
                extras_failed: false,
                system_failed: false,
                error: summary.note,
            });
            entry.system_failed = true;
        } else {
            ok_system_updates.push(summary);
        }
    }

    for (channel, failure) in provider_failures {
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
        final_rows.push(CheckRow {
            tool: format!("system:{channel}"),
            channel,
            result: "unverified".into(),
            installed: "unknown".into(),
            latest: String::new(),
            note: format!("{scope} {}", failure.error),
            warning: true,
            release_notes: None,
            hint: None,
        });
    }

    if ctx.config.release_notes {
        let mut guard = links.lock().await;
        let before_len = guard.0.len();
        guard.0.retain(|_, link| unix_secs().saturating_sub(link.saved) < RELEASE_NOTES_TTL);
        if guard.0.len() != before_len {
            guard.1 = true;
        }
        if guard.0.len() > RELEASE_NOTES_LIMIT {
            let mut oldest: Vec<_> = guard.0.iter().map(|(key, value)| (value.saved, key.clone())).collect();
            oldest.sort_unstable();
            let remove = guard.0.len() - RELEASE_NOTES_LIMIT;
            for (_, key) in oldest.into_iter().take(remove) {
                guard.0.remove(&key);
            }
            guard.1 = true;
        }
        if guard.1 {
            if let Ok(data) = serde_json::to_vec(&guard.0) {
                let _ = Paths::write_private_atomic_nosync(&cache_path, &data);
            }
        }
    }
    Ok((final_rows, ok_system_updates))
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

fn extra_target(manager: &str, name: &str) -> Target {
    Target {
        id: format!("pkg:{manager}:{name}"),
        channel: manager.to_owned(),
        spec: name.to_owned(),
        label: name.to_owned(),
        is_bulk: name == "*",
        ..Target::default()
    }
}

async fn automatic_extra_targets(
    ctx: &Arc<EngineContext>,
    permits: &Arc<Semaphore>,
) -> (Vec<(Target, Installed)>, Vec<(String, String)>) {
    let mut covered = BTreeSet::new();
    for entry in ctx.catalog.all_for_platform(ctx.provider_ctx.platform) {
        for target in entry_targets(entry, ctx.provider_ctx.platform) {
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
    for (order, &manager) in OWNER_ORDER.iter().enumerate() {
        if manager == "recipe"
            || !automatic_extras(manager)
            || ctx.prefs.extras_mode(manager) == "off"
            || (manager == "mas" && ctx.prefs.mas == "off")
        {
            continue;
        }
        let Some(provider) = ctx.registry.get(manager) else { continue };
        let pctx = ctx.provider_ctx.clone();
        let permits = Arc::clone(permits);
        tasks.spawn(async move {
            let _permit = permits.acquire().await.ok()?;
            if !provider_available(&pctx, provider.as_ref()).await {
                return None;
            }
            let result = provider.extras(&pctx).await;
            Some((order, manager, result))
        });
    }

    let mut by_order = Vec::new();
    while let Some(joined) = tasks.join_next().await {
        if let Ok(Some(item)) = joined {
            by_order.push(item);
        }
    }
    by_order.sort_by_key(|(order, _, _)| *order);

    let mut output = Vec::new();
    let mut errors = Vec::new();
    let mut seen_paths = BTreeMap::new();
    for (_, manager, result) in by_order {
        let records = match result {
            Ok(records) => records,
            Err(err) => {
                errors.push((manager.to_owned(), sanitize_and_redact(&err.to_string())));
                continue;
            }
        };
        if records.iter().any(|record| record.explicit) {
            mark_channel_warm(&ctx.provider_ctx, manager).await;
        }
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
                if *seen_paths.entry(key).or_insert(manager) != manager
                    && !transport(&extra_target(manager, &record.name))
                {
                    continue;
                }
            }
            let mut target = extra_target(manager, &record.name);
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
    (output, errors)
}

fn is_app_bundle(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
}

fn check_update_state(channel: &str, installed: &Installed, latest: &str) -> &'static str {
    if !has_known_version(latest) {
        return "unverified";
    }
    if channel == "brew-cask" {
        if let Some(app) = installed.path.as_deref().filter(|path| is_app_bundle(path)) {
            if let Ok(info) = read_app_info(app) {
                return match bundle_relation(
                    info.short_version.as_deref().unwrap_or_default(),
                    info.bundle_version.as_deref().unwrap_or_default(),
                    latest,
                ) {
                    "older" => "available",
                    "same" | "newer" => "unchanged",
                    _ => "unverified",
                };
            }
        }
        if !has_known_version(&installed.version) {
            return "unverified";
        }
        return if version_is_greater(latest, &installed.version) {
            "available"
        } else {
            "unchanged"
        };
    }
    if !has_known_version(&installed.version) {
        return "unverified";
    }
    if channel_vercmp(channel, latest, &installed.version) == Ordering::Greater {
        "available"
    } else {
        "unchanged"
    }
}

fn newer_reference<'a>(channel: &str, installed: &'a str, latest: &'a str) -> &'a str {
    match (has_known_version(installed), has_known_version(latest)) {
        (true, true) => {
            let latest_is_newer = if channel == "brew-cask" {
                version_is_greater(latest, installed)
            } else {
                channel_vercmp(channel, latest, installed) == Ordering::Greater
            };
            if latest_is_newer { latest } else { installed }
        }
        (false, true) => latest,
        (true, false) => installed,
        (false, false) => "",
    }
}

fn is_valid_https_url(url: &str) -> bool {
    let trimmed = url.trim();
    trimmed.starts_with("https://") && !trimmed.chars().any(char::is_whitespace)
}

fn github_release_url(url: &str) -> Option<String> {
    let trimmed = url.trim();
    if is_valid_https_url(trimmed)
        && trimmed.starts_with("https://github.com/")
        && trimmed.contains("/releases/")
    {
        Some(sanitize_and_redact(trimmed))
    } else {
        None
    }
}

fn release_version_matches(release_version: &str, latest_version: &str, channel: &str) -> bool {
    if !has_known_version(release_version) || !has_known_version(latest_version) {
        return false;
    }
    let norm_ch = if channel == "brew-cask" { "brew" } else { channel };
    let left = upstream_version(release_version, "");
    let right = upstream_version(latest_version, norm_ch);
    !left.is_empty() && !right.is_empty() && version_cmp(&left, &right) == Ordering::Equal
}

async fn resolve_release_notes(
    ctx: &EngineContext,
    entry: Option<&CatalogEntry>,
    channel: &str,
    latest: &Latest,
    links: &Mutex<(BTreeMap<String, ReleaseLink>, bool)>,
) -> Option<String> {
    if let Some(link) = latest.release_notes.as_deref().filter(|link| is_valid_https_url(link)) {
        return Some(sanitize_and_redact(link.trim()));
    }
    if let Some(link) = github_release_url(&latest.source) {
        return Some(link);
    }
    let repo = entry.and_then(|entry| parse_github_owner_repo(&entry.docs))?;
    github_link(ctx, &repo, &latest.version, channel, links).await
}

async fn check_one(
    ctx: &EngineContext,
    id: &str,
    inventory: Option<(Target, Installed)>,
    explicit: bool,
    plan_mode: bool,
    links: &Mutex<(BTreeMap<String, ReleaseLink>, bool)>,
) -> Option<CheckOutcome> {
    let mut row = CheckRow { tool: sanitize_and_redact(id), ..CheckRow::default() };
    let entry = ctx.catalog.get(id);
    let explicit_pick = entry.is_some_and(|entry| ctx.channels.picks.contains_key(&entry.id));
    let (target, installed, alternatives, copies, read_errors) = if let Some((target, installed)) = inventory {
        (target, Some(installed), Vec::new(), Vec::new(), Vec::new())
    } else if let Some(entry) = entry {
        let (resolution, read_errors) = resolve_channel_with_errors(ctx, entry).await;
        let default_channel = default_provider_channel(entry, ctx.provider_ctx.platform);
        let Some(target) = resolution.target else {
            if !resolution.copies.is_empty() {
                row.installed = best_copy(&resolution.copies, &default_channel)
                    .map(|(_, copy)| sanitize_and_redact(&copy.version))
                    .filter(|ver| !ver.is_empty())
                    .unwrap_or_else(|| "installed".into());
                let base_target = Target { id: entry.id.clone(), ..Target::default() };
                if let Some(reason) = target_policy_reason(
                    &ctx.prefs,
                    &ctx.catalog,
                    ctx.provider_ctx.platform,
                    &base_target,
                )
                .or_else(|| {
                    resolution.copies.iter().find_map(|(old, _)| {
                        target_policy_reason(&ctx.prefs, &ctx.catalog, ctx.provider_ctx.platform, old)
                    })
                }) {
                    row.result = "skipped".into();
                    row.note = reason;
                    return Some(CheckOutcome { row: Some(row), read_errors, installed_any: true });
                }
                if !resolution.note.is_empty() {
                    row.result = "unverified".into();
                    row.warning = true;
                    row.note = sanitize_and_redact(&resolution.note);
                    return Some(CheckOutcome { row: Some(row), read_errors, installed_any: true });
                }
            }
            if !explicit {
                return (!read_errors.is_empty()).then_some(CheckOutcome {
                    row: None,
                    read_errors,
                    installed_any: false,
                });
            }
            if !resolution.note.is_empty() {
                row.warning = true;
                row.result = "unverified".into();
                row.installed = "unknown".into();
                row.note = sanitize_and_redact(&resolution.note);
            } else {
                row.result = "skipped".into();
                row.note = "No available channel.".into();
            }
            return Some(CheckOutcome { row: Some(row), read_errors, installed_any: false });
        };
        let installed = resolution.installed.or_else(|| {
            resolution.copies.iter().find(|(copy, _)| copy == &target).map(|(_, installed)| installed.clone())
        });
        let (target, installed, note) = if installed.is_none()
            && !resolution.copies.is_empty()
            && !explicit_pick
            && (!explicit || resolution.note.is_empty())
        {
            if let Some((best_target, best_installed)) = best_copy(&resolution.copies, &default_channel) {
                (best_target.clone(), Some(best_installed.clone()), String::new())
            } else {
                (target, installed, resolution.note)
            }
        } else {
            (target, installed, resolution.note)
        };
        row.note = sanitize_and_redact(&note);
        (target, installed, resolution.alternatives, resolution.copies, read_errors)
    } else if let Some(target) = direct_target(id) {
        let Some(provider) = ctx.registry.get(&target.channel).filter(|_| {
            !(target.channel == "recipe" && ctx.prefs.recipes == "off")
                && !(target.channel == "mas" && ctx.prefs.mas == "off")
        }) else {
            row.result = "skipped".into();
            row.note = "The channel is unavailable or disabled.".into();
            return explicit.then_some(CheckOutcome { row: Some(row), read_errors: Vec::new(), installed_any: false });
        };
        if !provider_available(&ctx.provider_ctx, provider.as_ref()).await {
            row.channel = target.channel.clone();
            row.result = "skipped".into();
            row.note = "The channel is unavailable or disabled.".into();
            return explicit.then_some(CheckOutcome { row: Some(row), read_errors: Vec::new(), installed_any: false });
        }
        let installed = match provider.installed(&ctx.provider_ctx, &target).await {
            Ok(installed) => installed,
            Err(err) => {
                row.channel = target.channel.clone();
                row.installed = "unknown".into();
                row.warning = true;
                row.note = sanitize_and_redact(&err.to_string());
                row.result = "unverified".into();
                return Some(CheckOutcome { row: Some(row), read_errors: Vec::new(), installed_any: false });
            }
        };
        (target, installed, Vec::new(), Vec::new(), Vec::new())
    } else {
        row.result = "skipped".into();
        row.note = "Unknown tool.".into();
        return explicit.then_some(CheckOutcome { row: Some(row), read_errors: Vec::new(), installed_any: false });
    };

    row.channel = target.channel.clone();
    let Some(installed) = installed else {
        let default_channel = entry
            .map(|entry| default_provider_channel(entry, ctx.provider_ctx.platform))
            .unwrap_or_default();
        if let Some((other_target, other_installed)) = best_copy(&copies, &default_channel) {
            row.installed = if other_installed.version.is_empty() {
                if row.note.is_empty() { "installed".into() } else { "unknown".into() }
            } else {
                sanitize_and_redact(&other_installed.version)
            };
            if let Some(note) = target_policy_reason(
                &ctx.prefs,
                &ctx.catalog,
                ctx.provider_ctx.platform,
                &target,
            )
            .or_else(|| {
                copies.iter().find_map(|(old, _)| {
                    target_policy_reason(&ctx.prefs, &ctx.catalog, ctx.provider_ctx.platform, old)
                })
            }) {
                row.result = "skipped".into();
                row.note = note;
                return Some(CheckOutcome { row: Some(row), read_errors, installed_any: true });
            }
            if !row.note.is_empty() {
                if !explicit && !read_errors.is_empty() {
                    return Some(CheckOutcome { row: None, read_errors, installed_any: false });
                }
                row.result = "unverified".into();
                row.warning = true;
                return Some(CheckOutcome { row: Some(row), read_errors, installed_any: false });
            }
            if explicit_pick {
                let switch_note = format!("Switch from {} to {}.", other_target.channel, target.channel);
                let Some(provider) = ctx.registry.get(&target.channel) else {
                    row.result = "skipped".into();
                    row.note = "No provider for this platform.".into();
                    return Some(CheckOutcome { row: Some(row), read_errors, installed_any: true });
                };
                match provider.latest(&ctx.provider_ctx, &target).await {
                    Ok(Some(latest)) if !latest.version.is_empty() => {
                        row.latest = sanitize_and_redact(&latest.version);
                        row.result = if plan_mode { "planned" } else { "available" }.into();
                        row.note = switch_note;
                        if ctx.config.release_notes {
                            row.release_notes =
                                resolve_release_notes(ctx, entry, &target.channel, &latest, links).await;
                        }
                    }
                    Ok(_) => {
                        row.result = if plan_mode { "planned" } else { "available" }.into();
                        row.note = switch_note;
                    }
                    Err(error) => {
                        row.result = "unverified".into();
                        row.note = format!("{switch_note} {}", sanitize_and_redact(&error.to_string()));
                        row.warning = true;
                    }
                }
                return Some(CheckOutcome { row: Some(row), read_errors, installed_any: true });
            }
        }

        if !row.note.is_empty() {
            if !explicit && !read_errors.is_empty() {
                return Some(CheckOutcome { row: None, read_errors, installed_any: false });
            }
            row.installed = "unknown".into();
            row.result = "unverified".into();
            row.warning = true;
            return Some(CheckOutcome { row: Some(row), read_errors, installed_any: false });
        }
        if !explicit {
            return (!read_errors.is_empty()).then_some(CheckOutcome {
                row: None,
                read_errors,
                installed_any: false,
            });
        }
        row.installed = "not installed".into();
        row.result = "skipped".into();
        return Some(CheckOutcome { row: Some(row), read_errors, installed_any: false });
    };

    row.installed = sanitize_and_redact(&installed.version);
    if let Some(note) = target_policy_reason(
        &ctx.prefs,
        &ctx.catalog,
        ctx.provider_ctx.platform,
        &target,
    ) {
        row.result = "skipped".into();
        row.note = note;
        return Some(CheckOutcome { row: Some(row), read_errors, installed_any: true });
    }
    let provider = ctx.registry.get(&target.channel)?;
    mark_channel_warm(&ctx.provider_ctx, &target.channel).await;
    match provider.latest(&ctx.provider_ctx, &target).await {
        Ok(Some(latest)) if !latest.version.is_empty() => {
            row.latest = sanitize_and_redact(&latest.version);
            let state = check_update_state(&target.channel, &installed, &latest.version);
            row.result = match state {
                "available" => if plan_mode { "planned" } else { "available" },
                other => other,
            }.into();
            if ctx.config.release_notes && matches!(row.result.as_str(), "planned" | "available") {
                row.release_notes =
                    resolve_release_notes(ctx, entry, &target.channel, &latest, links).await;
            }
        }
        Ok(_) => {
            row.result = "unverified".into();
            row.note = "Latest version could not be verified.".into();
        }
        Err(error) => {
            row.result = "unverified".into();
            row.note = sanitize_and_redact(&error.to_string());
            row.warning = true;
        }
    }
    if alternatives.iter().any(|alt| alt.channel != target.channel)
        && matches!(ctx.channels.policy.as_str(), "newest" | "keep")
        && !ctx.channels.picks.contains_key(&target.id)
    {
        let reference = newer_reference(&target.channel, &installed.version, &row.latest);
        if has_known_version(reference) {
            row.hint = cross_channel_hint(ctx, &target.channel, reference, &alternatives).await
                .map(|hint| sanitize_and_redact(&hint));
        }
    }
    Some(CheckOutcome { row: Some(row), read_errors, installed_any: true })
}

async fn github_link(
    ctx: &EngineContext,
    repo: &str,
    version: &str,
    channel: &str,
    cache: &Mutex<(BTreeMap<String, ReleaseLink>, bool)>,
) -> Option<String> {
    let repo_key = repo.to_ascii_lowercase();
    if !ctx.provider_ctx.refresh {
        let cached = {
            let guard = cache.lock().await;
            guard.0.get(&repo_key)
                .or_else(|| guard.0.get(repo))
                .filter(|link| unix_secs().saturating_sub(link.saved) < RELEASE_NOTES_TTL)
                .cloned()
        };
        if let Some(link) = cached {
            return (release_version_matches(&link.version, version, channel)
                && is_valid_https_url(&link.url))
                .then_some(link.url);
        }
    }
    let memo_key = format!("check:github_release:{repo_key}");
    let fetched = ctx.provider_ctx.memo
        .get_or_try_init(&memo_key, || async {
            let release = ctx.provider_ctx.net.github_latest_release(repo).await.ok().flatten();
            Ok(release.and_then(|release| {
                let url = sanitize_and_redact(release.url.trim());
                is_valid_https_url(&url).then(|| ReleaseLink {
                    saved: unix_secs(),
                    version: release.version,
                    url,
                })
            }))
        })
        .await
        .ok()?;
    let link = fetched.as_ref().as_ref()?.clone();
    let matched = release_version_matches(&link.version, version, channel)
        .then(|| link.url.clone());
    {
        let mut guard = cache.lock().await;
        if repo_key != repo {
            guard.0.remove(repo);
        }
        guard.0.insert(repo_key, link);
        guard.1 = true;
    }
    matched
}

async fn system_updates_with_permits(
    ctx: &EngineContext,
    permits: &Arc<Semaphore>,
    filter: Option<&BTreeSet<&str>>,
) -> Vec<SystemUpdateSummary> {
    let mut tasks = JoinSet::new();
    for (index, &manager) in SYSTEM_ORDER.iter().enumerate() {
        if let Some(allowed) = filter {
            if !allowed.contains(manager) {
                continue;
            }
        }
        if manager == "mas" && ctx.prefs.mas == "off" {
            continue;
        }
        let Some(provider) = ctx.registry.get(manager) else { continue };
        let ctx = ctx.provider_ctx.clone();
        let permits = Arc::clone(permits);
        tasks.spawn(async move {
            let _permit = permits.acquire().await.ok()?;
            if !provider_available(&ctx, provider.as_ref()).await { return None; }
            let summary = match provider.outdated(&ctx).await {
                Ok(updates) if updates.is_empty() => return None,
                Ok(updates) => {
                    let mut items: Vec<_> = updates.into_keys().map(|item| sanitize_and_redact(&item)).collect();
                    items.sort_unstable();
                    SystemUpdateSummary { manager: manager.into(), count: items.len() as u32, items, note: String::new() }
                }
                Err(err) => SystemUpdateSummary {
                    manager: manager.into(), note: sanitize_and_redact(&err.to_string()), ..SystemUpdateSummary::default()
                },
            };
            Some((index, summary))
        });
    }
    let mut output = Vec::new();
    while let Some(result) = tasks.join_next().await {
        if let Ok(Some(row)) = result { output.push(row); }
    }
    output.sort_by_key(|(index, _)| *index);
    output.into_iter().map(|(_, row)| row).collect()
}
