//! Update engine shared by the CLI, fleet and TUI.

pub mod channels;
pub mod check;
pub mod cleanup;
pub mod execute;
pub mod history;
mod npm_path;
pub mod plan;
pub mod prefs;
pub mod report;
pub mod selfupdate;
mod telemetry;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::catalog::{self, Catalog};
use crate::config::Config;
use crate::error::{AiupError, Result};
use crate::model::{PlatformKind, RebootStatus, SystemUpdateSummary, ToolResult};
use crate::net::NetClient;
use crate::paths::Paths;
use crate::providers::{ProviderContext, ProviderRegistry, ReadMemo};

pub use check::run_check;
pub use execute::run_update;

#[derive(Clone)]
pub struct EngineContext {
    pub config: Arc<Config>,
    pub paths: Arc<Paths>,
    pub catalog: Arc<Catalog>,
    pub registry: Arc<ProviderRegistry>,
    pub provider_ctx: ProviderContext,
    pub prefs: prefs::Preferences,
    pub channels: channels::ChannelConfig,
}

impl EngineContext {
    pub fn build(
        config: Config,
        interactive: bool,
        no_sudo: bool,
        dry_run: bool,
        force: bool,
        refresh: bool,
        fleet_coordinator: bool,
    ) -> Result<Self> {
        let config = Arc::new(config);
        let paths = Arc::new(Paths::resolve(&config)?);
        let platform = PlatformKind::current();
        let prefs = prefs::load_preferences(&paths)?;
        let channels = channels::load_channels(&paths)?;
        let provider_ctx = ProviderContext {
            net: NetClient::new(&config, &paths)?,
            platform,
            interactive,
            no_sudo: no_sudo || config.no_sudo || prefs.sudo == "never",
            dry_run,
            force,
            refresh,
            fleet_coordinator,
            config: Arc::clone(&config),
            paths: Arc::clone(&paths),
            memo: Arc::new(ReadMemo::new()),
        };
        Ok(Self {
            catalog: Arc::new(catalog::load(&config)?),
            registry: Arc::new(ProviderRegistry::for_platform(platform)),
            config,
            paths,
            provider_ctx,
            prefs,
            channels,
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct RunRequest {
    pub mode: String,
    pub tools: Vec<String>,
    pub no_install: bool,
    pub system_only: bool,
    pub yes: bool,
    pub json: bool,
    pub verbose: bool,
    pub show_unchanged: bool,
    pub events_jsonl: bool,
    pub run_id: Option<String>,
    pub defer_transport_last: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CoverageDiff {
    pub schema: String,
    pub platform: String,
    pub first: bool,
    pub since: Option<String>,
    pub saved: String,
    pub new: Vec<Value>,
    pub gone: Vec<Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RunReport {
    pub schema: String,
    pub mode: String,
    pub platform: String,
    pub duration: u64,
    pub interrupted: bool,
    pub counts: BTreeMap<String, usize>,
    pub log: Option<String>,
    pub tools: Vec<ToolResult>,
    pub since_last_run: Option<CoverageDiff>,
    pub system_updates: Vec<SystemUpdateSummary>,
    pub reboot: Option<RebootStatus>,
    pub freed_bytes: u64,
    pub exit_code: i32,
    pub note: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CheckReport {
    pub schema: String,
    pub mode: String,
    pub platform: String,
    pub duration: u64,
    pub interrupted: bool,
    pub counts: BTreeMap<String, usize>,
    pub checked: bool,
    pub tools: Vec<CheckRow>,
    pub system_updates: Vec<SystemUpdateSummary>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CheckRow {
    pub tool: String,
    pub channel: String,
    pub result: String,
    pub installed: String,
    pub latest: String,
    pub note: String,
    pub warning: bool,
    pub release_notes: Option<String>,
    pub hint: Option<String>,
}

pub async fn coverage_diff(ctx: &EngineContext, save: bool) -> Result<CoverageDiff> {
    Ok(coverage_diff_with_incomplete(ctx, save).await?.0)
}

pub(crate) async fn coverage_diff_with_incomplete(
    ctx: &EngineContext,
    save: bool,
) -> Result<(CoverageDiff, Vec<String>)> {
    let (diff, incomplete, _) = coverage_with_inventory(ctx, save).await?;
    Ok((diff, incomplete))
}

async fn collect_coverage_inventory(
    ctx: &EngineContext,
) -> Result<(crate::detect::Inventory, Vec<String>)> {
    crate::detect::collect_inventory_with_memo(ctx, ctx.provider_ctx.refresh).await
}

pub(crate) async fn coverage_with_inventory(
    ctx: &EngineContext,
    save: bool,
) -> Result<(CoverageDiff, Vec<String>, crate::detect::Inventory)> {
    let path = ctx.paths.inventory_seen_file();
    let platform = ctx.provider_ctx.platform.as_str();
    let prior = prefs::read_bounded(&path)?
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .filter(|value| {
            value.get("schema").and_then(Value::as_str) == Some("aiup-seen-v1")
                || value.get("platform").and_then(Value::as_str) == Some(platform)
        });
    // Run provider target discovery first so provider inventories and session-level
    // launch diagnostics (such as winget os error 1920) populate ctx.provider_ctx.memo
    // before detection runs.
    let (targets, mut failed_providers, mut unknown_failure) =
        plan::installed_targets_with_errors(ctx).await?;
    let (inventory, detect_warnings) = collect_coverage_inventory(ctx).await?;
    for warning in &detect_warnings {
        if let Some(provider) = warning
            .strip_prefix("Could not read ")
            .and_then(|rest| rest.split(" inventory.").next())
            .filter(|name| !name.is_empty() && !name.chars().any(char::is_whitespace))
        {
            failed_providers.insert(provider.to_owned());
        } else {
            unknown_failure = true;
        }
    }
    let incomplete = !failed_providers.is_empty() || unknown_failure || !detect_warnings.is_empty();

    let mut current = BTreeMap::new();
    for (target, installed) in targets {
        current.insert(target.id.clone(), json!({
            "id": target.id, "source": target.channel, "label": target.label,
            "population": if target.id.starts_with("pkg:") { "packages" } else { "managed" },
            "version": installed.version,
        }));
    }
    for item in inventory.items.iter().filter(|item| item.kind == "detected") {
        let kind = if item.id.starts_with("detected:app:") { "app" } else { "command" };
        let name = crate::redact::sanitize_and_redact(&item.name);
        let id = format!("det:{kind}:{}", name.to_ascii_lowercase());
        current.entry(id.clone()).or_insert_with(|| json!({
            "id": id, "source": item.owner, "label": name, "population": "detected",
            "version": crate::redact::sanitize_and_redact(&item.version),
        }));
    }
    let mut old: BTreeMap<_, _> = prior.as_ref().and_then(|value| value.get("items"))
        .and_then(Value::as_object).into_iter().flatten()
        .map(|(id, item)| (id.clone(), item.clone())).collect();
    if let Some(ids) = prior.as_ref().and_then(|value| value.get("ids")) {
        for id in prefs::strings(ids) {
            old.entry(id.to_owned()).or_insert_with(|| json!({ "id": id }));
        }
    }

    let since = prior.as_ref().and_then(|value| value.get("saved")).and_then(|value| {
        value.as_str().map(str::to_owned).or_else(|| value.as_u64().map(crate::timeutil::format_iso_utc))
    });
    let now = crate::timeutil::iso_utc_now();
    let new = if prior.is_some() {
        current.iter().filter(|(id, _)| !old.contains_key(*id)).map(|(_, item)| item.clone()).collect()
    } else {
        Vec::new()
    };
    let gone = old
        .iter()
        .filter(|(id, item)| {
            !current.contains_key(*id)
                && !affected_by_failed_providers(
                    id,
                    item,
                    &failed_providers,
                    unknown_failure,
                    &ctx.catalog,
                    ctx.provider_ctx.platform,
                )
        })
        .map(|(_, item)| item.clone())
        .collect();
    if save && !incomplete {
        let data = serde_json::to_vec(&json!({
            "schema": "aiup-inventory-seen-v1", "platform": platform, "saved": &now, "items": current,
        }))?;
        if data.len() > prefs::MAX_STATE_BYTES {
            return Err(AiupError::Config("Coverage inventory exceeds 1 MiB.".into()));
        }
        Paths::write_private_atomic(&path, &data)?;
    }
    let saved = if save && incomplete {
        since.clone().unwrap_or_default()
    } else {
        now
    };
    let incomplete_providers = if !failed_providers.is_empty() {
        failed_providers.into_iter().collect()
    } else if incomplete {
        vec!["inventory".into()]
    } else {
        Vec::new()
    };
    Ok((
        CoverageDiff {
            schema: "aiup-coverage-new-v1".into(),
            platform: platform.into(),
            first: prior.is_none(),
            since,
            saved,
            new,
            gone,
        },
        incomplete_providers,
        inventory,
    ))
}

fn affected_by_failed_providers(
    id: &str,
    item: &Value,
    failed_providers: &BTreeSet<String>,
    unknown_failure: bool,
    catalog: &Catalog,
    platform: PlatformKind,
) -> bool {
    if unknown_failure {
        return true;
    }
    if failed_providers.is_empty() {
        return false;
    }
    if let Some(source) = item.get("source").and_then(Value::as_str) {
        if failed_providers.contains(source) {
            return true;
        }
    } else {
        // Legacy `ids`-only entries carry no source metadata.
        return true;
    }
    if let Some((manager, _)) = plan::package_id(id) {
        if failed_providers.contains(manager) {
            return true;
        }
    }
    for (prefix, manager) in [("bc:", "brew-cask"), ("bf:", "brew"), ("mas:", "mas")] {
        if id.starts_with(prefix) && failed_providers.contains(manager) {
            return true;
        }
    }
    if let Some(entry) = catalog.get(id) {
        if channels::entry_targets(entry, platform)
            .iter()
            .any(|target| failed_providers.contains(&target.channel))
        {
            return true;
        }
    }
    false
}

pub async fn export_state(ctx: &EngineContext, dest: Option<&Path>) -> Result<String> {
    let mut tools = BTreeSet::new();
    let mut packages: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (target, _) in plan::installed_targets(ctx).await? {
        if let Some((manager, name)) = plan::package_id(&target.id) {
            if prefs::valid_package(name) {
                packages.entry(manager.to_owned()).or_default().insert(name.to_owned());
            }
        } else if portable_id(&target.id, ctx.provider_ctx.platform) {
            tools.insert(target.id);
        }
    }
    let formulae = packages.get("brew");
    let casks = packages.get("brew-cask");
    let mut settings = ctx.prefs.clone();
    settings.extra_fields.clear();
    settings.updaters.clear();
    settings.excluded.retain(|id| portable_id(id, ctx.provider_ctx.platform));
    settings.holds.retain(|id, _| portable_id(id, ctx.provider_ctx.platform));
    for members in settings.groups.values_mut() {
        members.retain(|id| portable_id(id, ctx.provider_ctx.platform));
    }
    settings.groups.retain(|_, members| !members.is_empty());
    settings.extras.retain(|manager, mode| prefs::valid_name(manager) && matches!(mode.as_str(), "auto" | "report" | "off"));

    let text = serde_json::to_string_pretty(&json!({
        "schema": "aiup-export-v1",
        "exported": crate::timeutil::today_local_ymd(),
        "aiup": crate::AIUP_VERSION,
        "platform": ctx.provider_ctx.platform,
        "tools": tools,
        "packages": packages,
        "homebrew": { "formulae": formulae.into_iter().flatten().collect::<Vec<_>>(),
                      "casks": casks.into_iter().flatten().collect::<Vec<_>>() },
        "preferences": settings,
    }))? + "\n";
    if let Some(path) = dest {
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(crate::paths::PRIVATE_FILE_MODE);
        }
        let mut file = options.open(path)?;
        if let Err(err) = file.write_all(text.as_bytes()).and_then(|_| file.sync_all()) {
            drop(file);
            let _ = fs::remove_file(path);
            return Err(err.into());
        }
        return Ok(format!("Saved export to {}.\n", path.display()));
    }
    Ok(text)
}

fn portable_id(id: &str, platform: PlatformKind) -> bool {
    prefs::valid_id(id)
        && !id.starts_with("usr:")
        && (platform == PlatformKind::MacOs
            || !["mas:", "pkg:mas:", "bc:", "brew-cask:", "pkg:brew-cask:", "di:app:"]
                .iter().any(|prefix| id.starts_with(*prefix)))
}

pub async fn import_state(ctx: &mut EngineContext, src: &Path, dry_run: bool) -> Result<String> {
    let bytes = prefs::read_bounded(src)?.ok_or_else(|| {
        AiupError::Usage(format!("Export file {} does not exist", src.display()))
    })?;
    let doc: Value = serde_json::from_slice(&bytes)?;
    if doc.get("schema").and_then(Value::as_str) != Some("aiup-export-v1") {
        return Err(AiupError::Usage("Expected an aiup-export-v1 file".into()));
    }
    let platform = ctx.provider_ctx.platform;
    let raw_prefs = doc.get("preferences").cloned().unwrap_or(Value::Null);
    let imported = prefs::Preferences::from_value(raw_prefs.clone());
    let mut merged = ctx.prefs.clone();
    for id in imported.excluded.iter().filter(|id| portable_id(id, platform)) {
        prefs::exclude_tool(&mut merged, id)?;
    }
    for (id, date) in imported.holds.iter().filter(|(id, _)| portable_id(id, platform)) {
        prefs::merge_hold(&mut merged, id, date)?;
    }
    for (name, members) in imported.groups {
        let members: Vec<_> = members.into_iter().filter(|id| portable_id(id, platform)).collect();
        if !members.is_empty() {
            prefs::set_group(&mut merged, &name, &members)?;
        }
    }
    for key in ["cleanup", "system", "mas", "aur", "recipes", "sudo"] {
        if key == "mas" && platform != PlatformKind::MacOs {
            continue;
        }
        if let Some(value) = raw_prefs.get(key).and_then(Value::as_str) {
            let _ = prefs::set_setting(&mut merged, key, value);
        }
    }
    for (manager, mode) in imported.extras {
        if manager != "mas" || platform == PlatformKind::MacOs {
            let _ = prefs::set_extras(&mut merged, &manager, &mode);
        }
    }

    let mut candidates = BTreeSet::new();
    for id in doc.get("tools").into_iter().flat_map(prefs::strings) {
        if portable_id(id, platform) && (ctx.catalog.get(id).is_some() || id.starts_with("mas:")) {
            candidates.insert(ctx.catalog.resolve_id(id).unwrap_or(id).to_owned());
        }
    }
    let mut packages = Vec::new();
    if let Some(lanes) = doc.get("packages").and_then(Value::as_object) {
        packages.extend(lanes.iter().map(|(manager, value)| (manager.as_str(), value)));
    }
    if let Some(homebrew) = doc.get("homebrew") {
        packages.extend(homebrew.get("formulae").map(|value| ("brew", value)));
        packages.extend(homebrew.get("casks").map(|value| ("brew-cask", value)));
    }
    for (manager, names) in packages {
        if ctx.registry.get(manager).is_none() {
            continue;
        }
        for name in prefs::strings(names).filter(|name| prefs::valid_package(name)) {
            let id = format!("pkg:{manager}:{name}");
            if portable_id(&id, platform) {
                candidates.insert(id);
            }
        }
    }

    let mut import_ctx = ctx.clone();
    import_ctx.prefs = merged;
    import_ctx.provider_ctx.no_sudo |= import_ctx.prefs.sudo == "never";
    import_ctx.provider_ctx.dry_run = true;
    let request = RunRequest {
        mode: "import".into(), tools: candidates.into_iter().collect(), ..RunRequest::default()
    };
    let jobs = if request.tools.is_empty() {
        Vec::new()
    } else {
        plan::build_plan(&import_ctx, &request).await?
    };
    let planned: Vec<_> = jobs.iter().filter(|job| !job.action.steps.is_empty())
        .map(|job| job.action.target.id.as_str()).collect();
    let mut summary = format!("Import preferences and install {} missing tools.\n", planned.len());
    if !planned.is_empty() {
        summary.push_str(&format!("  {}\n", planned.join(", ")));
    }
    if dry_run || ctx.provider_ctx.dry_run {
        return Ok(summary);
    }
    if !ctx.provider_ctx.interactive || !crate::platform::term::is_tty_stdin() {
        return Err(AiupError::Usage("Import needs a terminal for confirmation. Use --dry-run to preview".into()));
    }
    if !confirm(&format!("{summary}Apply this import? [y/N] "))? {
        return Ok("Import cancelled.\n".into());
    }
    import_ctx.provider_ctx.dry_run = false;
    let jobs = if request.tools.is_empty() {
        Vec::new()
    } else {
        plan::build_plan(&import_ctx, &request).await?
    };
    prefs::save_preferences(&ctx.paths, &import_ctx.prefs)?;
    ctx.prefs = import_ctx.prefs;
    ctx.provider_ctx.no_sudo = import_ctx.provider_ctx.no_sudo;
    if !jobs.is_empty() {
        let result = execute::run_planned(ctx, &RunRequest { yes: true, ..request }, jobs).await?;
        summary.push_str(&report::render_run_table(&result, false, false));
        if result.exit_code != 0 {
            return Err(if result.interrupted { AiupError::Interrupted } else { AiupError::Other(summary) });
        }
    }
    Ok(summary)
}

pub(crate) fn confirm(prompt: &str) -> Result<bool> {
    eprint!("{prompt}");
    io::stderr().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    Ok(matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes"))
}
