//! Channel preferences, target resolution, and upstream version hints.

use std::collections::BTreeMap;

use crate::error::{AiupError, Result};
use crate::model::{CatalogEntry, Installed, PlatformKind, Target};
use crate::paths::Paths;
use crate::providers::OWNER_ORDER;
use crate::versions::cross_channel_upstream_is_greater;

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
            choices.picks.entry(tool.to_owned()).or_insert_with(|| choice.to_owned());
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
    if platform == PlatformKind::MacOs {
        return entry_targets(entry, platform).into_iter().next()
            .map(|target| target.channel).unwrap_or_default();
    }
    crate::catalog::loader::default_channel_for(entry, platform).to_owned()
}

pub async fn resolve_channel(ctx: &EngineContext, entry: &CatalogEntry) -> ChannelResolution {
    let mut resolution = ChannelResolution::default();
    let mut read_error = None;
    for target in entry_targets(entry, ctx.provider_ctx.platform) {
        let Some(provider) = ctx.registry.get(&target.channel) else { continue };
        if !provider.is_available(&ctx.provider_ctx).await {
            continue;
        }
        resolution.alternatives.push(target.clone());
        match provider.installed(&ctx.provider_ctx, &target).await {
            Ok(Some(installed)) => resolution.copies.push((target, installed)),
            Ok(None) => {}
            Err(err) => {
                read_error.get_or_insert_with(|| err.to_string());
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
        resolution.copies.first().map(|(target, _)| target)
    } else if policy == "system" {
        resolution.alternatives.iter().find(|target| super::plan::is_system_manager(&target.channel))
    } else if policy != "newest" {
        resolution.alternatives.iter().find(|target| target.channel == policy)
    } else {
        let mut best: Option<&(Target, Installed)> = None;
        for copy in &resolution.copies {
            if best.is_none_or(|current| {
                cross_channel_upstream_is_greater(
                    &copy.1.version, &current.1.version, &copy.0.channel, &current.0.channel,
                )
            }) {
                best = Some(copy);
            }
        }
        best.map(|(target, _)| target)
    };
    let explicit_unavailable = !resolution.note.is_empty();
    resolution.target = selected.or_else(|| {
        (!explicit_unavailable).then(|| {
            resolution.copies.first().map(|(target, _)| target)
                .or_else(|| resolution.alternatives.iter().find(|target| target.channel == default))
                .or_else(|| resolution.alternatives.first())
        }).flatten()
    }).cloned();
    resolution.installed = resolution.target.as_ref().and_then(|target| {
        resolution.copies.iter().find(|(copy, _)| copy == target).map(|(_, installed)| installed.clone())
    });
    if resolution.installed.is_none() && resolution.note.is_empty() {
        if let Some(error) = read_error {
            resolution.note = format!("Could not read installation state. {error}");
        }
    }
    resolution
}

pub async fn cross_channel_hint(
    ctx: &EngineContext,
    channel: &str,
    version: &str,
    alternatives: &[Target],
) -> Option<String> {
    let mut best: Option<(String, String)> = None;
    for target in alternatives.iter().filter(|target| target.channel != channel) {
        let Some(provider) = ctx.registry.get(&target.channel) else { continue };
        let Ok(Some(latest)) = provider.latest(&ctx.provider_ctx, target).await else { continue };
        let (baseline, baseline_channel) = best.as_ref()
            .map(|(version, channel)| (version.as_str(), channel.as_str()))
            .unwrap_or((version, channel));
        if cross_channel_upstream_is_greater(&latest.version, baseline, &target.channel, baseline_channel) {
            best = Some((latest.version, target.channel.clone()));
        }
    }
    best.map(|(version, channel)| format!("{version} is available on {channel}."))
}
