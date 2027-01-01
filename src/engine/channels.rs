//! Channel preferences, target resolution, and upstream version hints.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use tokio::task::JoinSet;

use crate::error::{AiupError, Result};
use crate::model::{CatalogEntry, Installed, PlatformKind, Target};
use crate::paths::Paths;
use crate::providers::{OWNER_ORDER, Provider, ProviderContext};
use crate::versions::{cross_channel_upstream_cmp, cross_channel_upstream_is_greater};

use super::EngineContext;
use super::prefs::{read_bounded, valid_name};

#[derive(Debug, Clone)]
pub struct ChannelConfig {
    pub policy: String,
    pub picks: BTreeMap<String, String>,
}

impl Default for ChannelConfig {
    fn default() -> Self {
        Self { policy: "newest".into(), picks: BTreeMap::new() }
    }
}

fn valid_policy(policy: &str) -> bool {
    matches!(policy, "newest" | "keep" | "system")
        || OWNER_ORDER.contains(&policy)
        || matches!(policy, "dmg" | "screenpipe-dmg" | "app" | "softwareupdate" | "windows-update" | "fwupd")
}

pub fn load_channels(paths: &Paths) -> Result<ChannelConfig> {
    let mut choices = ChannelConfig::default();
    let Some(data) = read_bounded(&paths.channels_file())? else {
        return Ok(choices);
    };
    for line in String::from_utf8_lossy(&data).lines() {
        let Some((tool, choice)) = line.split_once('\t') else { continue };
        let choice = choice.trim();
        if tool == "*" {
            if valid_policy(choice) {
                choices.policy = choice.to_owned();
            }
        } else if valid_name(tool) && valid_name(choice) {
            choices.picks.insert(tool.to_owned(), choice.to_owned());
        }
    }
    Ok(choices)
}

pub fn save_channels(paths: &Paths, choices: &ChannelConfig) -> Result<()> {
    if !valid_policy(&choices.policy)
        || choices.picks.iter().any(|(tool, channel)| !valid_name(tool) || !valid_name(channel))
    {
        return Err(AiupError::Usage("Invalid channel policy or tool channel".into()));
    }
    let mut text = format!("*\t{}\n", choices.policy);
    for (tool, channel) in &choices.picks {
        text.push_str(&format!("{tool}\t{channel}\n"));
    }
    Paths::write_private_atomic(&paths.channels_file(), text.as_bytes())
}

pub fn write_channel(paths: &Paths, tool: &str, channel: &str) -> Result<()> {
    let mut choices = load_channels(paths)?;
    if tool == "*" {
        choices.policy = if channel.is_empty() { "newest" } else { channel }.to_owned();
    } else if channel.is_empty() {
        choices.picks.remove(tool);
    } else {
        choices.picks.insert(tool.to_owned(), channel.to_owned());
    }
    save_channels(paths, &choices)
}

#[derive(Debug, Clone, Default)]
pub struct ChannelResolution {
    pub target: Option<Target>,
    pub installed: Option<Installed>,
    pub alternatives: Vec<Target>,
    pub copies: Vec<(Target, Installed)>,
    pub note: String,
}

pub(crate) fn entry_targets(entry: &CatalogEntry, platform: PlatformKind) -> Vec<Target> {
    let make = |channel: &str, spec: &str| Target {
        id: entry.id.clone(),
        channel: channel.to_owned(),
        spec: spec.to_owned(),
        label: entry.label.clone(),
        commands: entry.commands.clone(),
        processes: entry.processes.clone(),
        ..Target::default()
    };

    if entry.id == crate::providers::agent_browser_chrome::CHANNEL {
        return vec![make(crate::providers::agent_browser_chrome::CHANNEL, &entry.id)];
    }
    if platform != PlatformKind::MacOs {
        return entry.targets_for(platform).iter().map(|t| make(&t.channel, &t.spec)).collect();
    }

    let package = if entry.macos_package.is_empty() { &entry.id } else { &entry.macos_package };
    let native = match (entry.kind.as_str(), entry.id.as_str()) {
        ("brew-formula", _) => make("brew", package),
        ("brew-cask", _) => make("brew-cask", package),
        ("aiup-npm", _) => make("npm", package),
        ("uv-tool", _) => make("uv", package),
        ("special", "brew") => make("vendor", "brew"),
        ("special", "npm") => make("brew", "node"),
        ("curl-installer", "uv") => make("uv", "uv"),
        ("app", "screenpipe") => make("screenpipe-dmg", package),
        ("app", _) => make("dmg", package),
        _ => make("vendor", package),
    };
    let mut targets = vec![native];
    for candidate in &entry.linux_targets {
        if matches!(candidate.channel.as_str(), "npm" | "uv" | "pipx" | "cargo" | "go" | "gem")
            && !targets.iter().any(|t| t.channel == candidate.channel)
        {
            targets.push(make(&candidate.channel, &candidate.spec));
        }
    }
    if entry.id == "brew" {
        if let Some(installer) = entry.linux_targets.iter().find(|target| target.channel == "script") {
            targets.push(make("script", &installer.spec));
        }
    }
    targets
}

pub fn default_provider_channel(entry: &CatalogEntry, platform: PlatformKind) -> String {
    if platform == PlatformKind::MacOs || entry.id == crate::providers::agent_browser_chrome::CHANNEL {
        return entry_targets(entry, platform).into_iter().next()
            .map(|target| target.channel).unwrap_or_default();
    }
    crate::catalog::loader::default_channel_for(entry, platform).to_owned()
}

pub(crate) fn has_known_version(version: &str) -> bool {
    let trimmed = version.trim();
    !trimmed.is_empty()
        && !trimmed.eq_ignore_ascii_case("unknown")
        && !trimmed.eq_ignore_ascii_case("latest")
}

fn channel_matches_policy(channel: &str, policy: &str) -> bool {
    channel == policy || (policy == "brew" && channel == "brew-cask")
}

fn norm_channel(channel: &str) -> &str {
    if channel == "brew-cask" { "brew" } else { channel }
}

fn prefer_installed_copy(
    candidate: &(Target, Installed),
    current: &(Target, Installed),
    default: &str,
) -> bool {
    let cand_known = has_known_version(&candidate.1.version);
    let curr_known = has_known_version(&current.1.version);
    match (cand_known, curr_known) {
        (true, false) => true,
        (false, true) => false,
        (true, true) => {
            match cross_channel_upstream_cmp(
                &candidate.1.version,
                &current.1.version,
                norm_channel(&candidate.0.channel),
                norm_channel(&current.0.channel),
            ) {
                Ordering::Greater => true,
                Ordering::Less => false,
                Ordering::Equal => {
                    candidate.0.channel == default && current.0.channel != default
                }
            }
        }
        (false, false) => candidate.0.channel == default && current.0.channel != default,
    }
}

pub(crate) fn best_copy<'a>(
    copies: &'a [(Target, Installed)],
    default: &str,
) -> Option<&'a (Target, Installed)> {
    let mut best: Option<&(Target, Installed)> = None;
    for copy in copies {
        if best.is_none_or(|current| prefer_installed_copy(copy, current, default)) {
            best = Some(copy);
        }
    }
    best
}

pub(crate) async fn provider_available(
    ctx: &ProviderContext,
    provider: &dyn Provider,
) -> bool {
    let key = format!("provider:available:{}", provider.name());
    ctx.memo
        .get_or_try_init(&key, || async { Ok(provider.is_available(ctx).await) })
        .await
        .map(|available| *available)
        .unwrap_or(false)
}

pub(crate) async fn mark_channel_warm(ctx: &ProviderContext, channel: &str) {
    if !channel.is_empty() {
        ctx.memo
            .insert(format!("engine:channel_warm:{channel}"), true)
            .await;
    }
}

async fn is_channel_warm(ctx: &ProviderContext, channel: &str) -> bool {
    ctx.memo
        .get::<bool>(&format!("engine:channel_warm:{channel}"))
        .await
        .is_some_and(|warm| *warm)
}

pub(crate) async fn resolve_channel_with_errors(
    ctx: &EngineContext,
    entry: &CatalogEntry,
) -> (ChannelResolution, Vec<(String, String)>) {
    let mut resolution = ChannelResolution::default();
    let mut read_errors: Vec<(String, String)> = Vec::new();
    for target in entry_targets(entry, ctx.provider_ctx.platform) {
        let Some(provider) = ctx.registry.get(&target.channel) else { continue };
        if !provider_available(&ctx.provider_ctx, provider.as_ref()).await {
            continue;
        }
        resolution.alternatives.push(target.clone());
        match provider.installed(&ctx.provider_ctx, &target).await {
            Ok(Some(installed)) => {
                mark_channel_warm(&ctx.provider_ctx, &target.channel).await;
                resolution.copies.push((target, installed));
            }
            Ok(None) => {}
            Err(err) => {
                read_errors.push((target.channel.clone(), err.to_string()));
            }
        }
    }

    let default = default_provider_channel(entry, ctx.provider_ctx.platform);
    let policy = ctx.channels.policy.as_str();
    let selected = if let Some(pick) = ctx.channels.picks.get(&entry.id) {
        let target = resolution.alternatives.iter().find(|target| &target.channel == pick);
        if target.is_none() {
            resolution.note = format!("Configured channel {pick} is unavailable.");
        }
        target
    } else if policy == "keep" {
        resolution.copies.iter()
            .find(|(target, _)| target.channel == default)
            .or_else(|| resolution.copies.first())
            .map(|(target, _)| target)
    } else if policy == "system" {
        resolution.copies.iter()
            .filter(|(target, _)| super::plan::is_system_manager(&target.channel))
            .find(|(target, _)| target.channel == default)
            .or_else(|| {
                resolution.copies.iter()
                    .find(|(target, _)| super::plan::is_system_manager(&target.channel))
            })
            .map(|(target, _)| target)
            .or_else(|| {
                resolution.alternatives.iter()
                    .filter(|target| super::plan::is_system_manager(&target.channel))
                    .find(|target| target.channel == default)
                    .or_else(|| {
                        resolution.alternatives.iter()
                            .find(|target| super::plan::is_system_manager(&target.channel))
                    })
            })
    } else if policy != "newest" {
        resolution.copies.iter()
            .filter(|(target, _)| channel_matches_policy(&target.channel, policy))
            .find(|(target, _)| target.channel == default)
            .or_else(|| {
                resolution.copies.iter()
                    .find(|(target, _)| channel_matches_policy(&target.channel, policy))
            })
            .map(|(target, _)| target)
            .or_else(|| {
                resolution.alternatives.iter()
                    .filter(|target| channel_matches_policy(&target.channel, policy))
                    .find(|target| target.channel == default)
                    .or_else(|| {
                        resolution.alternatives.iter()
                            .find(|target| channel_matches_policy(&target.channel, policy))
                    })
            })
    } else {
        best_copy(&resolution.copies, &default).map(|(target, _)| target)
    };
    let explicit_unavailable = !resolution.note.is_empty();
    resolution.target = selected.or_else(|| {
        (!explicit_unavailable).then(|| {
            best_copy(&resolution.copies, &default)
                .map(|(target, _)| target)
                .or_else(|| resolution.alternatives.iter().find(|target| target.channel == default))
                .or_else(|| resolution.alternatives.first())
        }).flatten()
    }).cloned();
    resolution.installed = resolution.target.as_ref().and_then(|target| {
        resolution.copies.iter().find(|(copy, _)| copy == target).map(|(_, installed)| installed.clone())
    });
    let relevant_error = if let Some(target) = &resolution.target {
        if ctx.channels.picks.contains_key(&entry.id) {
            read_errors.iter().find(|(channel, _)| channel == &target.channel)
        } else {
            read_errors.iter()
                .find(|(channel, _)| channel == &target.channel)
                .or_else(|| read_errors.first())
        }
    } else {
        read_errors.first()
    };
    if resolution.installed.is_none() && resolution.note.is_empty() {
        if let Some((err_channel, error)) = relevant_error {
            resolution.note = format!("Could not read {err_channel} installation state. {error}");
        }
    }
    (resolution, read_errors)
}

pub async fn resolve_channel(ctx: &EngineContext, entry: &CatalogEntry) -> ChannelResolution {
    resolve_channel_with_errors(ctx, entry).await.0
}

fn installed_only_latest(channel: &str) -> bool {
    matches!(
        channel,
        "pacman"
            | "apt"
            | "dnf"
            | "zypper"
            | "flatpak"
            | "snap"
            | "winget"
            | "choco"
            | "mas"
            | "mise"
            | "appx"
            | "windows-update"
            | "softwareupdate"
            | "recipe"
    )
}

fn slow_hint_channel(channel: &str) -> bool {
    matches!(
        channel,
        "pacman" | "apt" | "dnf" | "zypper" | "winget" | "mas" | "brew" | "brew-cask"
    )
}

pub async fn cross_channel_hint(
    ctx: &EngineContext,
    channel: &str,
    version: &str,
    alternatives: &[Target],
) -> Option<String> {
    if !matches!(ctx.channels.policy.as_str(), "newest" | "keep") || !has_known_version(version) {
        return None;
    }
    if alternatives
        .iter()
        .any(|target| !target.id.is_empty() && ctx.channels.picks.contains_key(&target.id))
    {
        return None;
    }
    let default_channel = alternatives
        .first()
        .and_then(|target| ctx.catalog.get(&target.id))
        .map(|entry| default_provider_channel(entry, ctx.provider_ctx.platform))
        .unwrap_or_default();

    let mut probes = JoinSet::new();
    for (index, target) in alternatives.iter().enumerate() {
        if target.channel == channel {
            continue;
        }
        if matches!((channel, target.channel.as_str()), ("vendor", "script") | ("script", "vendor")) {
            continue;
        }
        if matches!(
            target.channel.as_str(),
            "appx" | "windows-update" | "softwareupdate" | "recipe"
        ) {
            continue;
        }
        if slow_hint_channel(&target.channel)
            && !is_channel_warm(&ctx.provider_ctx, &target.channel).await
        {
            continue;
        }
        let Some(provider) = ctx.registry.get(&target.channel) else { continue };
        let pctx = ctx.provider_ctx.clone();
        let target = target.clone();
        probes.spawn(async move {
            if !provider_available(&pctx, provider.as_ref()).await {
                return None;
            }
            if installed_only_latest(&target.channel) {
                match provider.installed(&pctx, &target).await {
                    Ok(Some(_)) => {}
                    _ => return None,
                }
            }
            let Ok(Some(latest)) = provider.latest(&pctx, &target).await else {
                return None;
            };
            if !has_known_version(&latest.version) {
                return None;
            }
            Some((index, latest.version, target.channel, target.id))
        });
    }

    let mut candidates = Vec::new();
    while let Some(joined) = probes.join_next().await {
        if let Ok(Some(candidate)) = joined {
            candidates.push(candidate);
        }
    }
    candidates.sort_by_key(|(index, _, _, _)| *index);

    let mut best: Option<(String, String, String)> = None;
    for (_, latest_version, alt_channel, tool_id) in candidates {
        let (baseline, baseline_channel) = best
            .as_ref()
            .map(|(ver, ch, _)| (ver.as_str(), ch.as_str()))
            .unwrap_or((version, channel));
        let norm_target = norm_channel(&alt_channel);
        let norm_base = norm_channel(baseline_channel);
        let better = if cross_channel_upstream_is_greater(&latest_version, baseline, norm_target, norm_base) {
            true
        } else {
            best.is_some()
                && alt_channel == default_channel
                && baseline_channel != default_channel
                && !cross_channel_upstream_is_greater(baseline, &latest_version, norm_base, norm_target)
                && cross_channel_upstream_cmp(&latest_version, baseline, norm_target, norm_base) == Ordering::Equal
        };
        if better {
            best = Some((latest_version, alt_channel, tool_id));
        }
    }
    best.map(|(version, channel, tool_id)| {
        if tool_id.is_empty() {
            format!("{version} is available on {channel}.")
        } else {
            format!("{version} is available on {channel}. Run aiup channel {tool_id} {channel}.")
        }
    })
}
