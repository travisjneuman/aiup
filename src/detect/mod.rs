//! Installed software inventory and local setup diagnostics.

mod owners;
mod scan;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::catalog::Catalog;
use crate::error::{AiupError, Result};
use crate::model::PlatformKind;
use crate::platform;
use crate::providers::{ProviderContext, ProviderRegistry};
use crate::timeutil::unix_secs;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InventoryItem {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub owner: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    #[serde(default)]
    pub commands: Vec<String>,
    pub managed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PathShadow {
    pub command: String,
    pub winner_path: PathBuf,
    pub winner_owner: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub winner_version: Option<String>,
    pub shadowed_path: PathBuf,
    pub shadowed_owner: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shadowed_version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Inventory {
    pub platform: PlatformKind,
    pub generated_at: u64,
    pub items: Vec<InventoryItem>,
    pub shadows: Vec<PathShadow>,
    pub duplicates: Vec<PathShadow>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorReport {
    pub warnings: Vec<String>,
    pub shadows: Vec<PathShadow>,
    pub missing_tools: Vec<String>,
    pub sudoers_snippet: String,
}

const WINGET_LAUNCH_ERROR_KEY: &str = "session:winget:launch_error";

pub fn invalidate_cache(paths: &crate::paths::Paths) {
    scan::invalidate_cache(paths);
}

pub async fn collect_inventory(
    ctx: &ProviderContext,
    catalog: &Catalog,
    registry: &ProviderRegistry,
    refresh: bool,
) -> Result<Inventory> {
    Ok(collect(ctx, Arc::new(catalog.clone()), registry, refresh, false).await?.0)
}

pub async fn collect_inventory_with_warnings(
    ctx: &ProviderContext,
    catalog: &Catalog,
    registry: &ProviderRegistry,
    refresh: bool,
) -> Result<(Inventory, Vec<String>)> {
    collect(ctx, Arc::new(catalog.clone()), registry, refresh, false).await
}

pub async fn collect_inventory_with_memo(
    ctx: &crate::engine::EngineContext,
    refresh: bool,
) -> Result<(Inventory, Vec<String>)> {
    collect(
        &ctx.provider_ctx,
        Arc::clone(&ctx.catalog),
        &ctx.registry,
        refresh,
        true,
    )
    .await
}

async fn collect(
    ctx: &ProviderContext,
    catalog: Arc<Catalog>,
    registry: &ProviderRegistry,
    refresh: bool,
    reuse_memo: bool,
) -> Result<(Inventory, Vec<String>)> {
    let sources = Arc::new(scan::Sources::new(ctx));
    let provider_names: Arc<[&'static str]> = registry.all().iter().map(|p| p.name()).collect();
    let fingerprint = if ctx.config.inventory_cache_ttl > 0 {
        scan::fingerprint_blocking(
            Arc::clone(&sources),
            Arc::clone(&catalog),
            Arc::clone(&provider_names),
        )
        .await
    } else {
        None
    };
    if let Some(fp) = fingerprint {
        if !refresh && !ctx.refresh {
            if let Some(inventory) = scan::load_cache(ctx, fp) {
                return Ok((inventory, Vec::new()));
            }
        }
    }

    let mut provider_ctx = ctx.clone();
    provider_ctx.refresh |= refresh;
    if !reuse_memo {
        // Each fresh snapshot shares its own memo, so a changed source cannot reuse an old read,
        // while preserving session-level launch diagnostics (such as winget os error 1920).
        provider_ctx.memo = Arc::default();
        if let Some(error) = ctx
            .memo
            .get::<crate::providers::win_system::WingetLaunchError>(WINGET_LAUNCH_ERROR_KEY)
            .await
        {
            provider_ctx.memo.insert(WINGET_LAUNCH_ERROR_KEY, (*error).clone()).await;
        }
    }
    let command_sources = sources.clone();
    let app_sources = sources.clone();
    let commands = tokio::task::spawn_blocking(move || scan::executables(&command_sources));
    let apps = tokio::task::spawn_blocking(move || scan::desktop_apps(&app_sources));
    let (commands, apps, (packages, npm_copies, warnings)) = tokio::join!(
        commands, apps, scan::packages(&provider_ctx, registry),
    );
    if !reuse_memo {
        if let Some(error) = provider_ctx
            .memo
            .get::<crate::providers::win_system::WingetLaunchError>(WINGET_LAUNCH_ERROR_KEY)
            .await
        {
            ctx.memo.insert(WINGET_LAUNCH_ERROR_KEY, (*error).clone()).await;
        }
    }
    let commands = commands.map_err(|err| AiupError::Other(format!("Could not scan PATH: {err}")))?;
    let apps = apps.map_err(|err| AiupError::Other(format!("Could not scan applications: {err}")))?;
    let merge_sources = sources.clone();
    let merge_catalog = Arc::clone(&catalog);
    let platform = ctx.platform;
    let (items, shadows, duplicates) = tokio::task::spawn_blocking(move || {
        owners::merge(&merge_catalog, platform, &merge_sources, &packages, &npm_copies, commands, apps)
    }).await.map_err(|err| AiupError::Other(format!("Could not resolve inventory ownership: {err}")))?;
    let inventory = Inventory { platform, generated_at: unix_secs(), items, shadows, duplicates };

    // Avoid caching an incomplete scan or one that overlapped an installation change.
    if let Some(fp) = fingerprint {
        if warnings.is_empty()
            && scan::fingerprint_blocking(
                Arc::clone(&sources),
                Arc::clone(&catalog),
                Arc::clone(&provider_names),
            )
            .await
                == Some(fp)
        {
            scan::save_cache(ctx, fp, &inventory);
        }
    }
    Ok((inventory, warnings))
}

pub fn format_inventory_plain(inv: &Inventory) -> String {
    let mut out = format!("Inventory for {} ({} installed items)\n", inv.platform, inv.items.len());
    if !inv.items.is_empty() {
        out.push_str("KIND\tID\tNAME\tOWNER\tVERSION\tPATH\n");
        for item in &inv.items {
            let _ = writeln!(out, "{}\t{}\t{}\t{}\t{}\t{}", plain(&item.kind), plain(&item.id),
                plain(&item.name), plain(&item.owner), plain(&item.version),
                item.path.as_deref().map_or_else(String::new, display_path));
        }
    }
    let _ = writeln!(out, "{} PATH shadows, {} catalog duplicates", inv.shadows.len(), inv.duplicates.len());
    out
}

pub fn format_inventory_json(inv: &Inventory) -> Result<String> {
    Ok(serde_json::to_string_pretty(inv)?)
}

pub async fn run_doctor(
    ctx: &ProviderContext,
    catalog: &Catalog,
    registry: &ProviderRegistry,
    details: bool,
) -> Result<DoctorReport> {
    Ok(run_doctor_with_duplicates(ctx, catalog, registry, details).await?.0)
}

pub(crate) async fn run_doctor_with_duplicates(
    ctx: &ProviderContext,
    catalog: &Catalog,
    registry: &ProviderRegistry,
    details: bool,
) -> Result<(DoctorReport, Vec<PathShadow>)> {
    let (inventory, mut warnings) =
        collect(ctx, Arc::new(catalog.clone()), registry, ctx.refresh, false).await?;
    let mut missing_tools = Vec::new();
    let expected_manager = match ctx.platform {
        PlatformKind::MacOs => Some("/usr/sbin/softwareupdate"),
        PlatformKind::Linux => match owners::linux_system_manager() {
            Some("apt") => Some("apt-get"),
            Some("dnf") if platform::which("dnf5").is_some() => Some("dnf5"),
            manager => manager,
        },
        PlatformKind::Windows => None,
    };
    if let Some(manager) = expected_manager.filter(|name| platform::which(name).is_none()) {
        missing_tools.push(manager.to_owned());
    }
    if expected_manager.is_some() && !ctx.no_sudo && !platform::is_root()
        && platform::which("sudo").is_none()
    {
        missing_tools.push("sudo".to_owned());
    }
    if !inventory.duplicates.is_empty() {
        let count = inventory.duplicates.len();
        let is_npm_pair = |dup: &PathShadow| {
            matches!(dup.winner_owner.as_str(), "npm" | "managed npm" | "outside npm")
                && matches!(dup.shadowed_owner.as_str(), "npm" | "managed npm" | "outside npm")
        };
        let npm_pairs = inventory.duplicates.iter().filter(|dup| is_npm_pair(dup)).count();
        let summary = if npm_pairs == count {
            if count == 1 {
                "Found 1 duplicate npm catalog installation.".to_owned()
            } else {
                format!("Found {count} duplicate npm catalog installations.")
            }
        } else if npm_pairs > 0 {
            format!("Found {count} additional catalog installations in other channels or npm prefixes.")
        } else {
            format!("Found {count} additional catalog installations in other channels.")
        };
        warnings.push(summary);
        if details {
            warnings.extend(inventory.duplicates.iter().map(describe_duplicate));
        }
    }
    let path = platform::original_path();
    if ctx.paths.local_bin.is_dir() && !path.as_deref().into_iter().flat_map(std::env::split_paths)
        .any(|dir| owners::path_key(&dir) == owners::path_key(&ctx.paths.local_bin))
    {
        warnings.push(format!("{} is outside PATH.", display_path(&ctx.paths.local_bin)));
    }
    Ok((DoctorReport {
        warnings, shadows: inventory.shadows, missing_tools,
        sudoers_snippet: generate_sudoers_snippet(ctx.platform),
    }, inventory.duplicates))
}

pub fn generate_sudoers_snippet(platform: PlatformKind) -> String {
    const MACOS: &[(&str, &[&str])] = &[("/usr/sbin/softwareupdate", &["--install *"])];
    const LINUX: &[(&str, &[&str])] = &[
        ("pacman", &["-Syu --noconfirm", "-Syu --noconfirm --ignore tailscale*"]),
        ("apt-get", &["update", "upgrade --with-new-pkgs -y"]),
        ("dnf5", &["upgrade -y", r"upgrade -y --exclude\=tailscale*"]),
        ("dnf", &["upgrade -y", r"upgrade -y --exclude\=tailscale*"]),
        ("zypper", &["--non-interactive update"]),
        ("snap", &["refresh"]),
        ("fwupdmgr", &["update --no-reboot-check -y --no-remote-check --no-unreported-check"]),
    ];
    if platform != PlatformKind::current() {
        return "Sudo setup must be generated on the destination host.\n".to_owned();
    }
    let managers = match platform {
        PlatformKind::MacOs => MACOS,
        PlatformKind::Linux => LINUX,
        PlatformKind::Windows => return "Windows uses Administrator elevation.\n".to_owned(),
    };
    let use_dnf5 = platform == PlatformKind::Linux && system_binary("dnf5").is_some();
    let mut commands = Vec::new();
    for &(manager, args) in managers {
        if manager == "dnf" && use_dnf5 {
            continue;
        }
        if let Some(path) = system_binary(manager) {
            commands.extend(args.iter().map(|args| format!("{} {args}", path.display())));
        }
    }
    if commands.is_empty() {
        return "No supported system update commands were found in the system directories.\n".to_owned();
    }
    format!(concat!(
        "# Replace your-login with the fleet account on this host.\n",
        "# Edit with sudo visudo -f /etc/sudoers.d/aiup.\n",
        "# Validate with sudo visudo -cf /etc/sudoers.d/aiup.\n",
        "your-login ALL=(root) NOPASSWD: {}\n",
    ), commands.join(", "))
}

fn system_binary(name: &str) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        ["/usr/bin", "/usr/sbin", "/bin", "/sbin"].into_iter()
            .map(|dir| Path::new(dir).join(name))
            .find(|path| {
                let Ok(resolved) = std::fs::canonicalize(path) else { return false; };
                let trusted = |path: &Path| path.ancestors().all(|entry| {
                    std::fs::metadata(entry).is_ok_and(|meta| meta.uid() == 0 && meta.mode() & 0o022 == 0)
                });
                trusted(path) && trusted(&resolved) && std::fs::metadata(path).is_ok_and(|meta| {
                    meta.is_file() && meta.permissions().mode() & 0o111 != 0
                })
            })
    }
    #[cfg(not(unix))]
    {
        let _ = name;
        None
    }
}

pub fn format_doctor_report(report: &DoctorReport, details: bool) -> String {
    let mut out = String::from("aiup doctor\n");
    if report.warnings.is_empty() && report.missing_tools.is_empty() && report.shadows.is_empty() {
        out.push_str("No setup issues found.\n");
    }
    for warning in &report.warnings {
        let _ = writeln!(out, "Warning: {}", plain(warning));
    }
    for tool in &report.missing_tools {
        let _ = writeln!(out, "Missing required command: {}", plain(tool));
    }
    if !report.shadows.is_empty() {
        let _ = writeln!(out, "{} PATH shadows", report.shadows.len());
        for shadow in &report.shadows {
            if details {
                let _ = writeln!(out, "{}", describe_shadow(shadow));
            } else {
                let _ = writeln!(out, "{}: {} precedes {}", plain(&shadow.command),
                    plain(&shadow.winner_owner), plain(&shadow.shadowed_owner));
            }
        }
    }
    out
}

pub fn format_owners_report(inv: &Inventory) -> String {
    if inv.items.is_empty() {
        return "No installed items found.\n".to_owned();
    }
    let mut out = String::from("ID\tOWNER\tCOMMANDS\tPATH\n");
    for item in &inv.items {
        let _ = writeln!(out, "{}\t{}\t{}\t{}", plain(&item.id), plain(&item.owner),
            plain(&item.commands.join(", ")), item.path.as_deref().map_or_else(String::new, display_path));
    }
    out
}

pub fn format_duplicates_report(inv: &Inventory) -> String {
    if inv.shadows.is_empty() && inv.duplicates.is_empty() {
        return "No PATH shadows or catalog duplicates found.\n".to_owned();
    }
    let mut out = String::new();
    for shadow in &inv.shadows {
        let _ = writeln!(out, "{}", describe_shadow(shadow));
    }
    for duplicate in &inv.duplicates {
        let _ = writeln!(out, "{}", describe_duplicate(duplicate));
    }
    out
}

fn describe_shadow(shadow: &PathShadow) -> String {
    format!("{}: {} ({}) shadows {} ({})", plain(&shadow.command),
        display_path(&shadow.winner_path),
        owner_with_version(&shadow.winner_owner, shadow.winner_version.as_deref()),
        display_path(&shadow.shadowed_path),
        owner_with_version(&shadow.shadowed_owner, shadow.shadowed_version.as_deref()))
}

fn describe_duplicate(duplicate: &PathShadow) -> String {
    format!("{}: {} ({}) and {} ({})", plain(&duplicate.command),
        owner_with_version(&duplicate.winner_owner, duplicate.winner_version.as_deref()),
        display_path(&duplicate.winner_path),
        owner_with_version(&duplicate.shadowed_owner, duplicate.shadowed_version.as_deref()),
        display_path(&duplicate.shadowed_path))
}

fn owner_with_version(owner: &str, version: Option<&str>) -> String {
    let owner = plain(owner);
    match version.map(str::trim).filter(|value| !value.is_empty()) {
        Some(ver) => format!("{owner} {}", plain(ver)),
        None => owner,
    }
}

fn display_path(path: &Path) -> String {
    if path.as_os_str().is_empty() { "path unavailable".to_owned() } else { plain(&path.to_string_lossy()) }
}

fn plain(value: &str) -> String {
    crate::redact::sanitize_terminal_text(value)
        .replace(['\n', '\r', '\t'], " ")
        .replace('\u{2014}', "-")
}
