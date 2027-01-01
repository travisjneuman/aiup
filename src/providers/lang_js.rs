//! JavaScript global packages, read directly from the managers' on-disk layouts.

use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::Value;

use super::{
    BoxFuture, Provider, ProviderContext, empty_action, make_step, probe_command_version,
    single_step_action,
};
use crate::error::Result;
use crate::model::{Action, ExecutionLane, Installed, Latest, PackageRecord, PlatformKind, Privilege, Target};
use crate::paths::Paths;
use crate::platform;
use crate::platform::proc::{RunOptions, run_command};
use crate::versions;

pub fn providers() -> Vec<Arc<dyn Provider>> {
    vec![Arc::new(NpmProvider), Arc::new(PnpmProvider), Arc::new(BunProvider)]
}

const MANIFEST_LIMIT: u64 = 1024 * 1024;
pub(super) const STEP_TIMEOUT_SECS: u64 = 1800;

pub(super) fn env_path(key: &str) -> Option<PathBuf> {
    env::var_os(key).map(PathBuf::from).filter(|p| p.is_absolute())
}

pub(super) fn read_text(path: &Path, limit: u64) -> Option<String> {
    if !fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    File::open(path).ok()?.take(limit + 1).read_to_string(&mut text).ok()?;
    (text.len() as u64 <= limit).then_some(text)
}

pub(super) fn read_json(path: &Path, limit: u64) -> Option<Value> {
    serde_json::from_str(&read_text(path, limit)?).ok()
}

pub(super) fn spec(target: &Target) -> &str {
    if target.spec.is_empty() { &target.id } else { &target.spec }
}

pub(super) fn checked_latest(version: Option<String>, source: &str) -> Option<Latest> {
    version.filter(|v| !v.is_empty()).map(|version| Latest {
        version,
        source: source.to_owned(),
        checked: true,
        ..Latest::default()
    })
}

pub(super) fn step_action(
    target: &Target,
    kind: &str,
    manager: &str,
    program: &Path,
    args: Vec<String>,
) -> Action {
    let batch = program.extension().and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"));
    if batch && args.iter().any(|arg| arg.contains(['"', '%', '&', '|', '<', '>', '^', '!', '\r', '\n'])) {
        return empty_action(target, kind, "These arguments cannot be passed safely to a Windows batch file.", Some("skipped"));
    }
    let step = make_step(
        program.to_string_lossy().into_owned(),
        args,
        Privilege::None,
        STEP_TIMEOUT_SECS,
        format!("{manager} {kind} {}", spec(target)),
    );
    single_step_action(target, kind, step, ExecutionLane::User(manager.to_owned()))
}

fn valid_package(name: &str) -> bool {
    fn valid_part(part: &str) -> bool {
        !part.is_empty() && !part.starts_with(['.', '-', '_'])
            && part.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~'))
    }
    if let Some(scoped) = name.strip_prefix('@') {
        scoped.split_once('/').is_some_and(|(scope, package)| valid_part(scope) && valid_part(package))
    } else {
        valid_part(name)
    }
}

#[derive(Clone)]
struct GlobalPackage {
    record: PackageRecord,
    local: bool,
}

type Globals = BTreeMap<String, GlobalPackage>;

// Keep scoped names component-wise even under a Windows verbatim prefix.
pub(crate) fn package_dir(root: &Path, name: &str) -> PathBuf {
    name.split('/').fold(root.to_owned(), |path, part| path.join(part))
}

fn package_in(
    root: &Path,
    real_root: Option<&Path>,
    manager: &str,
    name: &str,
    requested: Option<&str>,
) -> Option<GlobalPackage> {
    if !valid_package(name) {
        return None;
    }
    let folder = package_dir(root, name);
    let metadata = read_json(&folder.join("package.json"), MANIFEST_LIMIT)?;
    let version = metadata.get("version")?.as_str()?.to_owned();
    let commands = match metadata.get("bin") {
        Some(Value::Object(bins)) => bins.keys().cloned().collect(),
        Some(Value::String(_)) => vec![name.rsplit('/').next()?.to_owned()],
        _ => Vec::new(),
    };
    let external_link = real_root
        .and_then(|root| fs::canonicalize(&folder).ok().map(|resolved| !resolved.starts_with(root)))
        .unwrap_or(false);
    let local = external_link || requested.is_some_and(non_registry_spec)
        || metadata.get("_resolved").and_then(Value::as_str).is_some_and(non_registry_resolution);
    Some(GlobalPackage {
        record: PackageRecord {
            manager: manager.to_owned(),
            name: name.to_owned(),
            version,
            explicit: true,
            path: Some(folder),
            commands,
            ..PackageRecord::default()
        },
        local,
    })
}

fn non_registry_spec(value: &str) -> bool {
    value.starts_with(['.', '/', '\\']) || value.contains([':', '/'])
}

fn non_registry_resolution(value: &str) -> bool {
    let registry_tarball = (value.starts_with("https://") || value.starts_with("http://")) && value.contains("/-/");
    !registry_tarball && non_registry_spec(value)
}

fn names_in(root: &Path) -> Vec<String> {
    let mut names = Vec::new();
    for entry in fs::read_dir(root).into_iter().flatten().flatten() {
        let Ok(name) = entry.file_name().into_string() else { continue };
        if name.starts_with('@') {
            for scoped in fs::read_dir(entry.path()).into_iter().flatten().flatten() {
                if let Ok(package) = scoped.file_name().into_string() {
                    names.push(format!("{name}/{package}"));
                }
            }
        } else if valid_package(&name) {
            names.push(name);
        }
    }
    names
}

fn requested_packages(project: &Path) -> BTreeMap<String, String> {
    let mut dependencies = BTreeMap::new();
    if let Some(metadata) = read_json(&project.join("package.json"), MANIFEST_LIMIT) {
        for key in ["dependencies", "optionalDependencies"] {
            if let Some(entries) = metadata.get(key).and_then(Value::as_object) {
                dependencies.extend(entries.iter().map(|(name, value)| {
                    (name.clone(), value.as_str().unwrap_or_default().to_owned())
                }));
            }
        }
    }
    dependencies
}

fn installed_package(package: &GlobalPackage) -> Installed {
    Installed {
        version: package.record.version.clone(),
        path: package.record.path.clone(),
        channel: package.record.manager.clone(),
        detail: if package.local { "Local or linked package".into() } else { String::new() },
        ..Installed::default()
    }
}

fn extras(globals: &Globals) -> Vec<PackageRecord> {
    globals.values().filter(|pkg| !pkg.local).map(|pkg| pkg.record.clone()).collect()
}

pub(super) async fn npm_latest(ctx: &ProviderContext, name: &str) -> Result<Option<String>> {
    if !valid_package(name) {
        return Ok(None);
    }
    let key = format!("npm:latest:{name}");
    Ok(ctx.memo.get_or_try_init(&key, || async { ctx.net.npm_latest(name).await })
        .await?
        .as_ref()
        .clone())
}

async fn registry_latest(ctx: &ProviderContext, target: &Target) -> Result<Option<Latest>> {
    Ok(checked_latest(npm_latest(ctx, spec(target)).await?, "npm registry"))
}

pub(crate) fn npm_modules(prefix: &Path, platform: PlatformKind) -> PathBuf {
    if platform == PlatformKind::Windows {
        prefix.join("node_modules")
    } else {
        prefix.join("lib").join("node_modules")
    }
}

fn npmrc_prefix(path: &Path, home: &Path) -> Option<PathBuf> {
    if !fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let file = File::open(path).ok()?;
    BufReader::new(file.take(MANIFEST_LIMIT)).lines().map_while(std::result::Result::ok)
        .filter_map(|line| {
            let (key, value) = line.split_once('=')?;
            if !key.trim().eq_ignore_ascii_case("prefix") {
                return None;
            }
            let value = value.trim().trim_matches(['\'', '"']);
            for marker in ["${HOME}/", "${USERPROFILE}/", "~/", "~\\"] {
                if let Some(relative) = value.strip_prefix(marker) {
                    return Some(home.join(relative));
                }
            }
            let prefix = PathBuf::from(value);
            prefix.is_absolute().then_some(prefix)
        }).last()
}

#[derive(Clone)]
pub(crate) struct NpmPackageCopy {
    pub record: PackageRecord,
    pub managed: bool,
}

#[derive(Clone)]
struct NpmInventory {
    primary: Globals,
    copies: Vec<NpmPackageCopy>,
}

fn canonical_path_key(path: &Path) -> PathBuf {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    #[cfg(windows)]
    {
        let text = resolved.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
        if let Some(unc) = text.strip_prefix(r"\\?\unc\") {
            return PathBuf::from(format!(r"\\{unc}"));
        }
        PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(&text))
    }
    #[cfg(not(windows))]
    resolved
}

pub(crate) fn npm_package_in(root: &Path, name: &str) -> Option<PackageRecord> {
    let real_root = fs::canonicalize(root).ok();
    package_in(root, real_root.as_deref(), "npm", name, None).map(|package| package.record)
}

pub(crate) fn npm_roots(ctx: &ProviderContext) -> Vec<PathBuf> {
    let mut roots = vec![npm_modules(&ctx.paths.npm_prefix, ctx.platform)];
    let home = Paths::home_dir().ok();
    let npm = platform::which("npm");
    let node_prefix = npm.as_ref().and_then(|path| {
        path.parent().and_then(|bin| {
            if ctx.platform == PlatformKind::Windows { Some(bin) } else { bin.parent() }
        })
    });
    let configured = env_path("npm_config_prefix").or_else(|| env_path("NPM_CONFIG_PREFIX"))
        .or_else(|| {
            let home = home.as_deref()?;
            let user_config = env_path("npm_config_userconfig")
                .or_else(|| env_path("NPM_CONFIG_USERCONFIG"))
                .unwrap_or_else(|| home.join(".npmrc"));
            npmrc_prefix(&user_config, home).or_else(|| {
                let global_config = env_path("npm_config_globalconfig")
                    .or_else(|| env_path("NPM_CONFIG_GLOBALCONFIG"))
                    .or_else(|| node_prefix.map(|p| p.join("etc/npmrc")))?;
                npmrc_prefix(&global_config, home)
            })
        });
    if let Some(prefix) = configured {
        roots.push(npm_modules(&prefix, ctx.platform));
    } else if ctx.platform == PlatformKind::Windows {
        if let Some(roaming) = env_path("APPDATA").or_else(|| home.map(|p| p.join("AppData/Roaming"))) {
            roots.push(npm_modules(&roaming.join("npm"), ctx.platform));
        }
    } else if let Some(prefix) = node_prefix {
        roots.push(npm_modules(prefix, ctx.platform));
        if prefix == Path::new("/usr") {
            // Debian-family npm also uses share/nodejs. The distro owns that tree.
            roots.push(PathBuf::from("/usr/local/lib/node_modules"));
        }
    }
    let mut seen = HashSet::new();
    roots.retain(|root| seen.insert(canonical_path_key(root)));
    roots
}

async fn npm_inventory(ctx: &ProviderContext) -> Result<Arc<NpmInventory>> {
    ctx.memo.get_or_try_init("provider:npm:globals", || async {
        let mut primary = Globals::new();
        let mut copies = Vec::new();
        let mut seen_folders: HashSet<(String, PathBuf)> = HashSet::new();
        for (index, root) in npm_roots(ctx).iter().enumerate() {
            let managed = index == 0;
            let real_root = fs::canonicalize(root).ok();
            for name in names_in(root) {
                if index > 0 && matches!(name.as_str(), "npm" | "corepack") {
                    continue;
                }
                if let Some(package) = package_in(root, real_root.as_deref(), "npm", &name, None) {
                    let folder_key = package
                        .record
                        .path
                        .as_deref()
                        .map(canonical_path_key)
                        .unwrap_or_default();
                    if seen_folders.insert((name.clone(), folder_key)) {
                        copies.push(NpmPackageCopy {
                            record: package.record.clone(),
                            managed,
                        });
                    }
                    primary.entry(name).or_insert(package);
                }
            }
        }
        Ok(NpmInventory { primary, copies })
    }).await
}

pub(crate) async fn npm_package_copies(ctx: &ProviderContext) -> Result<Vec<NpmPackageCopy>> {
    Ok(npm_inventory(ctx).await?.copies.clone())
}

async fn npm_cli_version(ctx: &ProviderContext, npm: &Path) -> Option<String> {
    let key = format!("provider:npm:cli_version:{}", npm.display());
    ctx.memo.get_or_try_init(&key, || async {
        Ok(probe_command_version(&npm.to_string_lossy(), &["--version"], 10).await)
    }).await.ok().and_then(|version| version.as_ref().clone())
}

struct NpmProvider;

impl NpmProvider {
    async fn change(&self, ctx: &ProviderContext, target: &Target, kind: &str) -> Result<Action> {
        let name = spec(target);
        let Some(npm) = platform::which("npm") else {
            return Ok(empty_action(target, kind, "npm is unavailable.", Some("skipped")));
        };
        if !valid_package(name) {
            return Ok(empty_action(target, kind, "Expected an npm registry package name.", Some("skipped")));
        }
        let managed = npm_modules(&ctx.paths.npm_prefix, ctx.platform);
        let managed_real = fs::canonicalize(&managed).ok();
        let installed = package_in(&managed, managed_real.as_deref(), self.name(), name, None);
        if kind == "remove" && installed.is_none() {
            return Ok(empty_action(target, kind, "No copy in aiup's npm prefix.", Some("skipped")));
        }
        let removing = kind == "remove";
        let mut args = vec![
            if removing { "uninstall" } else { "install" }.to_owned(),
            "--prefix".into(), ctx.paths.npm_prefix.to_string_lossy().into_owned(),
            "-g".into(), "--no-audit".into(), "--no-fund".into(),
        ];

        let mut note = String::new();
        if !removing {
            let current = npm_inventory(ctx).await?.primary.get(name).cloned();
            if current.as_ref().is_some_and(|package| package.local) {
                return Ok(empty_action(target, kind, "This npm package is installed from a local or linked source.", Some("skipped")));
            }
            if installed.is_none() {
                if let Some(external) = &current {
                    let location = external.record.path.as_deref()
                        .map(|path| format!(" ({})", path.display()))
                        .unwrap_or_default();
                    return Ok(empty_action(
                        target,
                        kind,
                        format!(
                            "This npm package is installed outside aiup's npm prefix{location}. Update or remove that copy with npm before letting aiup manage it."
                        ),
                        Some("deferred"),
                    ));
                }
            }
            if ctx.config.npm_provenance_check {
                if let Some(current) = current {
                    if let Some(latest) = npm_latest(ctx, name).await? {
                        if latest != current.record.version {
                            let current_key = format!("npm:provenance:{name}:{}", current.record.version);
                            let (current_prov, latest_prov) =
                                if let Some(cached) = ctx.memo.get::<Option<bool>>(&current_key).await {
                                    let cp = *cached;
                                    let lp = if cp == Some(true) {
                                        npm_provenance(ctx, name, &latest).await
                                    } else {
                                        None
                                    };
                                    (cp, lp)
                                } else {
                                    tokio::join!(
                                        npm_provenance(ctx, name, &current.record.version),
                                        npm_provenance(ctx, name, &latest),
                                    )
                                };
                            if current_prov == Some(true) && latest_prov == Some(false) {
                                note = format!(
                                    "{name} {latest} has no provenance record. Installed version {} has one.",
                                    current.record.version
                                );
                                if !ctx.dry_run {
                                    let approved = ctx.interactive && confirm_provenance(note.clone()).await;
                                    if !approved {
                                        return Ok(empty_action(target, kind,
                                            format!("{note} Run aiup only {} in a terminal to review the release.", target.id),
                                            Some("deferred")));
                                    }
                                    note.push_str(" Approved in the terminal.");
                                }
                            }
                        }
                    }
                }
            }
        }

        if let Some(allowed) = (!removing).then(|| npm_allowed_scripts(name)).flatten() {
            let Some(version) = npm_cli_version(ctx, &npm).await
                .filter(|version| !versions::version_cmp(version, "11.19.0").is_lt()) else {
                return Ok(empty_action(target, kind, "This package needs lifecycle scripts. Use npm 11.19 or newer for script policy support.", Some("deferred")));
            };
            args.push("--ignore-scripts=false".into());
            args.push("--dangerously-allow-all-scripts=false".into());
            // npm 11 needs a strict preflight. npm 12 blocks unlisted scripts at execution.
            if versions::version_cmp(&version, "12.0.0").is_lt() {
                args.push("--strict-allow-scripts".into());
            }
            args.push(format!("--allow-scripts={allowed}"));
        } else {
            args.push("--ignore-scripts".into());
        }
        args.push("--".into());
        args.push(if removing { name.to_owned() } else { format!("{name}@latest") });
        let mut action = step_action(target, kind, self.name(), &npm, args);
        if action.note.is_empty() {
            action.note = note;
        }
        Ok(action)
    }
}

async fn confirm_provenance(note: String) -> bool {
    if crossterm::terminal::is_raw_mode_enabled().unwrap_or(false) {
        return false;
    }
    static PROMPT: Mutex<()> = Mutex::new(());
    fn ask(note: &str) -> std::io::Result<bool> {
        let _prompt = PROMPT.lock().unwrap_or_else(|poison| poison.into_inner());
        let (input, output) = if cfg!(windows) { ("CONIN$", "CONOUT$") } else { ("/dev/tty", "/dev/tty") };
        let mut input = BufReader::new(File::open(input)?);
        let mut output = OpenOptions::new().write(true).open(output)?;
        write!(output, "{note}\nContinue with this npm update? [y/N] ")?;
        output.flush()?;
        let mut answer = String::new();
        input.read_line(&mut answer)?;
        Ok(matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes"))
    }
    tokio::task::spawn_blocking(move || ask(&note).unwrap_or(false)).await.unwrap_or(false)
}

fn npm_allowed_scripts(name: &str) -> Option<&'static str> {
    match name {
        "wrangler" => Some("esbuild,workerd"),
        "pnpm" => Some("pnpm"),
        // Their postinstall links the native binary; without it every call goes through Node.
        "agent-browser" => Some("agent-browser"),
        "agent-desktop" => Some("agent-desktop"),
        "@remotion/cli" | "@earendil-works/pi-coding-agent" | "@mariozechner/pi-coding-agent" => Some("esbuild"),
        _ => None,
    }
}

async fn npm_provenance(ctx: &ProviderContext, package: &str, version: &str) -> Option<bool> {
    if !valid_package(package)
        || version.is_empty()
        || !version.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'_' | b'-'))
    {
        return None;
    }
    let key = format!("npm:provenance:{package}:{version}");
    ctx.memo.get_or_try_init(&key, || async {
        let version = version.replace('+', "%2b");
        let Ok(metadata) = ctx.net.get_json_cached::<Value>(
            &format!("https://registry.npmjs.org/{package}/{version}"),
            ctx.net.default_timeout_secs(), ctx.net.default_max_bytes(),
        ).await else {
            return Ok(None);
        };
        let Some(dist) = metadata.get("dist").and_then(Value::as_object) else {
            return Ok(None);
        };
        let attestation = dist.get("attestations").and_then(|a| a.get("provenance"));
        Ok(Some(attestation.is_some_and(|p| !p.is_null() && p != &Value::Bool(false))))
    }).await.ok().and_then(|provenance| *provenance)
}

impl Provider for NpmProvider {
    fn name(&self) -> &'static str { "npm" }

    fn is_available<'a>(&'a self, _: &'a ProviderContext) -> BoxFuture<'a, bool> {
        Box::pin(async { platform::which("npm").is_some() })
    }

    fn installed<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Option<Installed>>> {
        Box::pin(async move { Ok(npm_inventory(ctx).await?.primary.get(spec(target)).map(installed_package)) })
    }

    fn latest<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Option<Latest>>> {
        Box::pin(registry_latest(ctx, target))
    }

    fn extras<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, Result<Vec<PackageRecord>>> {
        Box::pin(async move { Ok(extras(&npm_inventory(ctx).await?.primary)) })
    }

    fn install<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(self.change(ctx, target, "install"))
    }

    fn update<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(self.change(ctx, target, "update"))
    }

    fn remove<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(self.change(ctx, target, "remove"))
    }
}

pub(super) fn pnpm_home(platform: PlatformKind) -> Option<PathBuf> {
    env_path("PNPM_HOME").or_else(|| {
        let home = Paths::home_dir().ok()?;
        Some(match platform {
            PlatformKind::MacOs => home.join("Library/pnpm"),
            PlatformKind::Linux => env_path("XDG_DATA_HOME").unwrap_or_else(|| home.join(".local/share")).join("pnpm"),
            PlatformKind::Windows => env_path("LOCALAPPDATA").unwrap_or_else(|| home.join("AppData/Local")).join("pnpm"),
        })
    })
}

fn pnpm_bins(ctx: &ProviderContext) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(configured) = env_path("npm_config_global_bin_dir").or_else(|| env_path("NPM_CONFIG_GLOBAL_BIN_DIR")) {
        dirs.push(configured);
    }
    if let Some(home) = pnpm_home(ctx.platform) {
        dirs.extend([home.join("bin"), home]);
    }
    dirs
}

pub(super) fn executable_in(dir: &Path, name: &str) -> Option<PathBuf> {
    let path = dir.join(name);
    platform::which(path.to_str()?)
}

fn pnpm_program(ctx: &ProviderContext) -> Option<PathBuf> {
    platform::which("pnpm").or_else(|| pnpm_bins(ctx).iter().find_map(|dir| executable_in(dir, "pnpm")))
}

fn pnpm_path(ctx: &ProviderContext) -> Option<String> {
    let mut dirs = pnpm_bins(ctx);
    if let Some(path) = env::var_os("PATH") {
        dirs.extend(env::split_paths(&path));
    }
    env::join_paths(dirs).ok().and_then(|path| path.into_string().ok())
}

fn pnpm_projects(ctx: &ProviderContext) -> Vec<PathBuf> {
    let root = env_path("npm_config_global_dir").or_else(|| env_path("NPM_CONFIG_GLOBAL_DIR"))
        .or_else(|| pnpm_home(ctx.platform).map(|home| home.join("global")));
    let Some(root) = root else { return Vec::new() };
    let mut projects = vec![root.clone()];
    for entry in fs::read_dir(&root).into_iter().flatten().flatten() {
        let epoch = entry.path();
        let numeric = entry.file_name().to_str().is_some_and(|name| {
            let suffix = name.strip_prefix('v').unwrap_or(name);
            !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit())
        });
        if !epoch.is_dir() || !numeric {
            continue;
        }
        if epoch.join("node_modules").is_dir() {
            projects.push(epoch);
            continue;
        }
        // Newer pnpm layouts can hold one global project per global install.
        for install in fs::read_dir(epoch).into_iter().flatten().flatten() {
            if install.path().join("package.json").is_file() {
                projects.push(install.path());
            }
        }
    }
    projects.sort_by(|a, b| b.cmp(a));
    projects
}

fn project_packages(project: &Path, manager: &str, allow_unlisted: bool) -> Globals {
    let root = project.join("node_modules");
    let real_root = fs::canonicalize(&root).ok();
    let requested = requested_packages(project);
    if requested.is_empty() && allow_unlisted && !project.join("package.json").is_file() {
        return names_in(&root).into_iter().filter_map(|name| {
            let package = package_in(&root, real_root.as_deref(), manager, &name, None)?;
            Some((name, package))
        }).collect();
    }
    requested.into_iter().filter_map(|(name, requested)| {
        let package = package_in(&root, real_root.as_deref(), manager, &name, Some(&requested))?;
        Some((name, package))
    }).collect()
}

async fn pnpm_packages(ctx: &ProviderContext) -> Result<Arc<Globals>> {
    ctx.memo.get_or_try_init("provider:pnpm:globals", || async {
        let mut packages = Globals::new();
        for project in pnpm_projects(ctx) {
            for (name, package) in project_packages(&project, "pnpm", true) {
                packages.entry(name).or_insert(package);
            }
        }
        if packages.is_empty() {
            packages = pnpm_list(ctx).await.unwrap_or_default();
        }
        Ok(packages)
    }).await
}

async fn pnpm_list(ctx: &ProviderContext) -> Option<Globals> {
    let pnpm = pnpm_program(ctx)?;
    let options = RunOptions {
        env: pnpm_path(ctx).map(|path| ("PATH".into(), path)).into_iter().collect(),
        timeout_secs: 30,
        max_bytes: 8 * 1024 * 1024,
        ..RunOptions::default()
    };
    let args = ["list", "--global", "--json", "--depth=0"].map(str::to_owned);
    let output = run_command(pnpm.to_str()?, &args, &options, None).await.ok()?;
    if output.exit_code != 0 {
        return None;
    }
    let data: Value = serde_json::from_str(&output.stdout).ok()?;
    let projects = data.as_array().map(Vec::as_slice).unwrap_or_else(|| std::slice::from_ref(&data));
    let mut packages = Globals::new();
    for project in projects {
        let Some(dependencies) = project.get("dependencies").and_then(Value::as_object) else { continue };
        for (name, info) in dependencies {
            let Some(version) = info.get("version").and_then(Value::as_str).filter(|_| valid_package(name)) else { continue };
            let path = info.get("path").and_then(Value::as_str).map(PathBuf::from).filter(|path| path.is_absolute());
            let local = non_registry_spec(version)
                || info.get("resolved").and_then(Value::as_str).is_some_and(non_registry_resolution);
            let record = PackageRecord {
                manager: "pnpm".into(), name: name.clone(), version: version.to_owned(), explicit: true,
                path, ..PackageRecord::default()
            };
            packages.entry(name.clone()).or_insert(GlobalPackage { record, local });
        }
    }
    Some(packages)
}

struct PnpmProvider;

impl PnpmProvider {
    async fn change(&self, ctx: &ProviderContext, target: &Target, kind: &str) -> Result<Action> {
        let name = spec(target);
        let Some(pnpm) = pnpm_program(ctx) else {
            return Ok(empty_action(target, kind, "pnpm is unavailable.", Some("skipped")));
        };
        let packages = pnpm_packages(ctx).await?;
        let Some(package) = packages.get(name) else {
            return Ok(empty_action(target, kind, "This package is not installed globally through pnpm.", Some("skipped")));
        };
        if kind == "update" && package.local {
            return Ok(empty_action(target, kind, "This pnpm package is installed from a local or linked source.", Some("skipped")));
        }
        let args = if kind == "remove" {
            vec!["remove".into(), "-g".into(), name.to_owned()]
        } else {
            vec!["add".into(), "-g".into(), format!("{name}@latest")]
        };
        let mut action = step_action(target, kind, self.name(), &pnpm, args);
        if let (Some(step), Some(path)) = (action.steps.first_mut(), pnpm_path(ctx)) {
            step.env.insert("PATH".into(), path);
        }
        Ok(action)
    }
}

impl Provider for PnpmProvider {
    fn name(&self) -> &'static str { "pnpm" }

    fn is_available<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, bool> {
        Box::pin(async move { pnpm_program(ctx).is_some() })
    }

    fn installed<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Option<Installed>>> {
        Box::pin(async move { Ok(pnpm_packages(ctx).await?.get(spec(target)).map(installed_package)) })
    }

    fn latest<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Option<Latest>>> {
        Box::pin(registry_latest(ctx, target))
    }

    fn extras<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, Result<Vec<PackageRecord>>> {
        Box::pin(async move { Ok(extras(pnpm_packages(ctx).await?.as_ref())) })
    }

    fn install<'a>(&'a self, _: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(async move {
            Ok(empty_action(target, "install", "Use the npm channel for a new global installation.", Some("skipped")))
        })
    }

    fn update<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(self.change(ctx, target, "update"))
    }

    fn remove<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(self.change(ctx, target, "remove"))
    }
}

fn bun_home() -> Option<PathBuf> {
    env_path("BUN_INSTALL").or_else(|| Paths::home_dir().ok().map(|home| home.join(".bun")))
}

fn bun_program() -> Option<PathBuf> {
    platform::which("bun").or_else(|| executable_in(&bun_home()?.join("bin"), "bun"))
}

fn bun_self_program() -> Option<PathBuf> {
    let home = bun_home()?;
    let canonical_home = fs::canonicalize(&home).unwrap_or_else(|_| home.clone());
    let is_owned = |candidate: &Path| {
        let resolved = fs::canonicalize(candidate).unwrap_or_else(|_| candidate.to_path_buf());
        super::lang_dev::path_within(&resolved, &canonical_home)
    };
    platform::which("bun")
        .filter(|path| is_owned(path))
        .or_else(|| executable_in(&home.join("bin"), "bun").filter(|path| is_owned(path)))
}

async fn bun_self_version(ctx: &ProviderContext, path: &Path) -> Option<String> {
    let key = format!("provider:bun:self_version:{}", path.display());
    ctx.memo.get_or_try_init(&key, || async {
        Ok(probe_command_version(&path.to_string_lossy(), &["--version"], 10).await)
    }).await.ok().and_then(|version| version.as_ref().clone())
}

async fn bun_packages(ctx: &ProviderContext) -> Result<Arc<Globals>> {
    ctx.memo.get_or_try_init("provider:bun:globals", || async {
        Ok(bun_home().map(|home| project_packages(&home.join("install/global"), "bun", true)).unwrap_or_default())
    }).await
}

struct BunProvider;

impl BunProvider {
    async fn change(&self, ctx: &ProviderContext, target: &Target, kind: &str) -> Result<Action> {
        let name = spec(target);
        let Some(bun) = bun_program() else {
            return Ok(empty_action(target, kind, "Bun is unavailable.", Some("skipped")));
        };
        if name == "bun" && kind == "update" {
            let Some(self_bun) = bun_self_program() else {
                return Ok(empty_action(target, kind, "Bun is managed outside its own install directory.", Some("skipped")));
            };
            return Ok(step_action(target, kind, self.name(), &self_bun, vec!["upgrade".into()]));
        }
        let packages = bun_packages(ctx).await?;
        let Some(package) = packages.get(name) else {
            return Ok(empty_action(target, kind, "This package is not installed globally through Bun.", Some("skipped")));
        };
        if kind == "update" && package.local {
            return Ok(empty_action(target, kind, "This Bun package is installed from a local or linked source.", Some("skipped")));
        }
        let args = if kind == "remove" {
            vec!["remove".into(), "-g".into(), name.to_owned()]
        } else {
            vec!["add".into(), "-g".into(), format!("{name}@latest")]
        };
        Ok(step_action(target, kind, self.name(), &bun, args))
    }
}

impl Provider for BunProvider {
    fn name(&self) -> &'static str { "bun" }

    fn is_available<'a>(&'a self, _: &'a ProviderContext) -> BoxFuture<'a, bool> {
        Box::pin(async { bun_program().is_some() })
    }

    fn installed<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Option<Installed>>> {
        Box::pin(async move {
            if spec(target) == "bun" {
                let Some(path) = bun_self_program() else { return Ok(None) };
                let version = bun_self_version(ctx, &path).await.unwrap_or_default();
                return Ok(Some(Installed { version, path: Some(path), channel: self.name().into(), ..Installed::default() }));
            }
            Ok(bun_packages(ctx).await?.get(spec(target)).map(installed_package))
        })
    }

    fn latest<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Option<Latest>>> {
        Box::pin(registry_latest(ctx, target))
    }

    fn extras<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, Result<Vec<PackageRecord>>> {
        Box::pin(async move { Ok(extras(bun_packages(ctx).await?.as_ref())) })
    }

    fn install<'a>(&'a self, _: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(async move {
            Ok(empty_action(target, "install", "Use the npm channel for a new global installation.", Some("skipped")))
        })
    }

    fn update<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(self.change(ctx, target, "update"))
    }

    fn remove<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(self.change(ctx, target, "remove"))
    }
}
