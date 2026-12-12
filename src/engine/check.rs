//! Read-only installed version and pending system update checks.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, Semaphore};
use tokio::task::JoinSet;

use crate::error::{AiupError, Result};
use crate::model::{Installed, SystemUpdateSummary, Target};
use crate::net::parse_github_owner_repo;
use crate::paths::Paths;
use crate::redact::sanitize_and_redact;
use crate::timeutil::unix_secs;
use crate::versions::channel_vercmp;

use super::channels::{cross_channel_hint, resolve_channel};
use super::plan::{SYSTEM_ORDER, automatic_extras, direct_target, package_targets};
use super::prefs::read_bounded;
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

async fn check_work(
    ctx: &Arc<EngineContext>,
    tools: &[String],
    include_system: bool,
    plan_mode: bool,
) -> Result<(Vec<CheckRow>, Vec<SystemUpdateSummary>)> {
    let cache_path = ctx.paths.release_notes_cache_file();
    let links: BTreeMap<String, ReleaseLink> = if ctx.config.release_notes {
        read_bounded(&cache_path).ok().flatten()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
    } else {
        BTreeMap::new()
    };
    let links = Arc::new(Mutex::new(links));
    let permits = Arc::new(Semaphore::new(ctx.config.check_workers.max(1)));
    let mut tasks = JoinSet::new();
    let work: Vec<_> = if tools.is_empty() {
        let mut catalog = ctx.catalog.all_for_platform(ctx.provider_ctx.platform).into_iter()
            .map(|entry| (entry.id.clone(), None)).collect::<Vec<_>>();
        if ctx.prefs.recipes == "on" {
            if let Ok(entries) = crate::catalog::load_recipes(&ctx.paths, ctx.provider_ctx.platform, true) {
                catalog.extend(entries.into_iter().filter_map(|entry| {
                    if entry.status != crate::catalog::RecipeStatus::Approved { return None; }
                    entry.recipe.map(|recipe| (recipe.item_id(), None))
                }));
            }
        }
        let extras = package_targets(ctx).await.into_iter().filter_map(|(target, installed)| {
            (automatic_extras(&target.channel) && ctx.prefs.extras_mode(&target.channel) != "off")
                .then(|| (target.id.clone(), Some((target, installed))))
        });
        catalog.into_iter().chain(extras).collect()
    } else {
        let mut seen = BTreeSet::new();
        tools.iter().map(|name| ctx.catalog.resolve_id(name).unwrap_or(name))
            .filter(|id| !id.starts_with("system:") && seen.insert(*id))
            .map(|id| (id.to_owned(), None)).collect()
    };
    for (index, (id, inventory)) in work.into_iter().enumerate() {
        let (ctx, permits, links) = (Arc::clone(ctx), Arc::clone(&permits), Arc::clone(&links));
        let explicit = !tools.is_empty();
        tasks.spawn(async move {
            let _permit = permits.acquire().await.ok()?;
            let row = check_one(&ctx, &id, inventory, explicit, plan_mode, &links).await?;
            Some((index, row))
        });
    }
    let system = async {
        if include_system {
            system_updates_with_permits(ctx, &permits).await
        } else {
            Vec::new()
        }
    };
    let rows = async {
        let mut rows = Vec::new();
        while let Some(task) = tasks.join_next().await {
            if let Some(row) = task.map_err(|err| AiupError::Other(format!("Version check stopped. {err}")))? {
                rows.push(row);
            }
        }
        rows.sort_by_key(|(index, _)| *index);
        Ok::<_, AiupError>(rows.into_iter().map(|(_, row)| row).collect())
    };
    let (rows, system) = tokio::join!(rows, system);
    if ctx.config.release_notes {
        let mut links = links.lock().await;
        links.retain(|_, link| unix_secs().saturating_sub(link.saved) < RELEASE_NOTES_TTL);
        if links.len() > RELEASE_NOTES_LIMIT {
            let mut oldest: Vec<_> = links.iter().map(|(key, value)| (value.saved, key.clone())).collect();
            oldest.sort_unstable();
            let remove = links.len() - RELEASE_NOTES_LIMIT;
            for (_, key) in oldest.into_iter().take(remove) { links.remove(&key); }
        }
        if !links.is_empty() {
            if let Ok(data) = serde_json::to_vec(&*links) {
                let _ = Paths::write_private_atomic(&cache_path, &data);
            }
        }
    }
    Ok((rows?, system))
}

async fn check_one(
    ctx: &EngineContext,
    id: &str,
    inventory: Option<(Target, Installed)>,
    explicit: bool,
    plan_mode: bool,
    links: &Mutex<BTreeMap<String, ReleaseLink>>,
) -> Option<CheckRow> {
    let mut row = CheckRow { tool: sanitize_and_redact(id), ..CheckRow::default() };
    let entry = ctx.catalog.get(id);
    let (target, installed, alternatives) = if let Some((target, installed)) = inventory {
        (target, Some(installed), Vec::new())
    } else if let Some(entry) = entry {
        let resolution = resolve_channel(ctx, entry).await;
        let Some(target) = resolution.target else {
            row.result = "skipped".into();
            row.note = if resolution.note.is_empty() { "No available channel.".into() } else { resolution.note };
            return explicit.then_some(row);
        };
        let installed = resolution.installed.or_else(|| {
            resolution.copies.into_iter().find(|(copy, _)| copy == &target).map(|(_, installed)| installed)
        });
        row.note = resolution.note;
        (target, installed, resolution.alternatives)
    } else if let Some(target) = direct_target(id) {
        let Some(provider) = ctx.registry.get(&target.channel).filter(|_| {
            !(target.channel == "recipe" && ctx.prefs.recipes == "off")
                && !(target.channel == "mas" && ctx.prefs.mas == "off")
        }) else {
            row.result = "skipped".into();
            row.note = "The channel is unavailable or disabled.".into();
            return explicit.then_some(row);
        };
        let installed = match provider.installed(&ctx.provider_ctx, &target).await {
            Ok(installed) => installed,
            Err(err) => {
                row.warning = true;
                row.note = sanitize_and_redact(&err.to_string());
                row.result = "unverified".into();
                return Some(row);
            }
        };
        (target, installed, Vec::new())
    } else {
        row.result = "skipped".into();
        row.note = "Unknown tool.".into();
        return explicit.then_some(row);
    };
    row.channel = target.channel.clone();
    let Some(installed) = installed else {
        row.installed = "not installed".into();
        row.result = if row.note.is_empty() { "skipped" } else { "unverified" }.into();
        row.warning = !row.note.is_empty();
        return (explicit || row.warning).then_some(row);
    };
    row.installed = sanitize_and_redact(&installed.version);
    if let Some(note) = ctx.prefs.policy_reason(&target.id) {
        row.result = "skipped".into();
        row.note = note;
        return Some(row);
    }
    let provider = ctx.registry.get(&target.channel)?;
    match provider.latest(&ctx.provider_ctx, &target).await {
        Ok(Some(latest)) if !latest.version.is_empty() => {
            row.latest = sanitize_and_redact(&latest.version);
            row.result = if installed.version.is_empty() || installed.version == "unknown" {
                "unverified"
            } else if channel_vercmp(&target.channel, &latest.version, &installed.version) == Ordering::Greater {
                if plan_mode { "planned" } else { "available" }
            } else {
                "unchanged"
            }.into();
            if ctx.config.release_notes && matches!(row.result.as_str(), "planned" | "available") {
                row.release_notes = latest.release_notes.filter(|link| link.starts_with("https://"))
                    .map(|link| sanitize_and_redact(&link));
                if row.release_notes.is_none() {
                    if let Some(repo) = entry.and_then(|entry| parse_github_owner_repo(&entry.docs)) {
                        row.release_notes = github_link(ctx, &repo, &latest.version, links).await;
                    }
                }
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
    let reference = if row.latest.is_empty() { &row.installed } else { &row.latest };
    row.hint = cross_channel_hint(ctx, &target.channel, reference, &alternatives).await
        .map(|hint| sanitize_and_redact(&hint));
    Some(row)
}

async fn github_link(
    ctx: &EngineContext,
    repo: &str,
    version: &str,
    cache: &Mutex<BTreeMap<String, ReleaseLink>>,
) -> Option<String> {
    if !ctx.provider_ctx.refresh {
        if let Some(link) = cache.lock().await.get(repo)
            .filter(|link| unix_secs().saturating_sub(link.saved) < RELEASE_NOTES_TTL).cloned()
        {
            return (link.version == version && link.url.starts_with("https://")).then_some(link.url);
        }
    }
    let release = ctx.provider_ctx.net.github_latest_release(repo).await.ok().flatten()?;
    if !release.url.starts_with("https://") {
        return None;
    }
    let link = ReleaseLink { saved: unix_secs(), version: release.version, url: sanitize_and_redact(&release.url) };
    let matched = (link.version == version).then(|| link.url.clone());
    cache.lock().await.insert(repo.to_owned(), link);
    matched
}

pub(crate) async fn pending_system_updates(ctx: &EngineContext) -> Vec<SystemUpdateSummary> {
    let permits = Arc::new(Semaphore::new(ctx.config.check_workers.max(1)));
    system_updates_with_permits(ctx, &permits).await
}

async fn system_updates_with_permits(
    ctx: &EngineContext, permits: &Arc<Semaphore>,
) -> Vec<SystemUpdateSummary> {
    let mut tasks = JoinSet::new();
    for (index, &manager) in SYSTEM_ORDER.iter().enumerate() {
        if manager == "mas" && ctx.prefs.mas == "off" {
            continue;
        }
        let Some(provider) = ctx.registry.get(manager) else { continue };
        let ctx = ctx.provider_ctx.clone();
        let permits = Arc::clone(permits);
        tasks.spawn(async move {
            let _permit = permits.acquire().await.ok()?;
            if !provider.is_available(&ctx).await { return None; }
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
