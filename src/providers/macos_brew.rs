//! Homebrew inventory, update metadata and actions for macOS and Linux.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;

use super::{
    BoxFuture, Provider, ProviderContext, empty_action, is_transport_last, make_step,
    single_step_action,
};
use crate::error::{AiupError, Result};
use crate::model::{Action, ExecutionLane, Installed, Latest, PackageRecord, PlatformKind, Privilege, Target};
use crate::platform::{
    self,
    plist::read_app_info,
    proc::{RunOptions, RunOutput, run_command, run_read},
};
use crate::versions::{bundle_relation, version_cmp, version_is_greater};

const RECEIPT_LIMIT: usize = 1024 * 1024;
const BREW_READ_LIMIT: usize = 8 * 1024 * 1024;

struct BrewProvider<const CASK: bool>;
type BrewFormulaProvider = BrewProvider<false>;
type BrewCaskProvider = BrewProvider<true>;

pub fn providers() -> Vec<Arc<dyn Provider>> {
    vec![Arc::new(BrewFormulaProvider::new()), Arc::new(BrewCaskProvider::new())]
}

pub fn linuxbrew_providers() -> Vec<Arc<dyn Provider>> {
    vec![Arc::new(BrewFormulaProvider::new())]
}

#[derive(Clone)]
struct Package {
    record: PackageRecord,
    tap: String,
    apps: Vec<PathBuf>,
    pkg_installer: bool,
}

impl Package {
    fn new(manager: &str, name: String, version: String, path: Option<PathBuf>) -> Self {
        Self {
            record: PackageRecord {
                manager: manager.into(),
                name,
                version,
                explicit: true,
                path,
                ..PackageRecord::default()
            },
            tap: String::new(),
            apps: Vec::new(),
            pkg_installer: false,
        }
    }
}

#[derive(Default, Clone)]
struct CaskArtifacts {
    apps: Vec<PathBuf>,
    commands: Vec<String>,
    pkg_installer: bool,
}

#[derive(Clone)]
struct ApiPackage {
    version: Option<String>,
    artifacts: CaskArtifacts,
}

type ApiIndex = HashMap<String, ApiPackage>;

impl<const CASK: bool> BrewProvider<CASK> {
    const fn new() -> Self {
        Self
    }

    fn supported(&self, ctx: &ProviderContext) -> bool {
        (cfg!(target_os = "macos") && ctx.platform == PlatformKind::MacOs)
            || (!CASK && cfg!(target_os = "linux") && ctx.platform == PlatformKind::Linux)
    }

    fn flag(&self) -> &'static str {
        if CASK { "--cask" } else { "--formula" }
    }

    async fn inventory(&self, ctx: &ProviderContext) -> Result<Arc<Vec<Package>>> {
        let key = format!("provider:{}:inventory", self.name());
        ctx.memo.get_or_try_init(&key, || async {
            let (program, prefix) = brew_location()?;
            if CASK {
                match read_caskroom(&prefix) {
                    Ok(packages) => Ok(packages),
                    Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
                    Err(err) => Err(err.into()),
                }
            } else {
                match read_cellar(&prefix) {
                    Ok(packages) => Ok(packages),
                    Err(_) => {
                        let output = brew_read(&program, &["list", "--versions", "--formula"]).await?;
                        Ok(parse_formula_list(&output.stdout))
                    }
                }
            }
        }).await
    }

    async fn api(&self, ctx: &ProviderContext) -> Result<Arc<Option<ApiIndex>>> {
        // Upstream API indexes are independent of local installs and should survive
        // provider invalidation after mutating brew steps in the same run.
        let key = if CASK { "brew:api_casks" } else { "brew:api_formulae" };
        // Parallel checks share one request and one parsed index, including
        // when the API is unavailable and the CLI fallback is needed.
        ctx.memo.get_or_try_init(key, || async {
            let response = if CASK {
                ctx.net.brew_casks_json().await
            } else {
                ctx.net.brew_formulae_json().await
            };
            Ok(response.ok().and_then(|value| build_api_index(&value, CASK)))
        }).await
    }

    async fn cli_outdated(&self, ctx: &ProviderContext) -> Result<Arc<HashMap<String, String>>> {
        let key = format!("provider:{}:cli_outdated", self.name());
        ctx.memo.get_or_try_init(&key, || async {
            let (program, _) = brew_location()?;
            let output = brew_read(&program, &["outdated", "--json=v2", self.flag()]).await?;
            let json: Value = serde_json::from_str(&output.stdout)?;
            let field = if CASK { "casks" } else { "formulae" };
            let rows = json[field].as_array().ok_or_else(|| {
                AiupError::Other(format!("Homebrew outdated output has no {field} list."))
            })?;
            let mut result = HashMap::new();
            for row in rows {
                let Some(version) = version_field(&row["current_version"]) else { continue };
                for key in ["name", "full_name", "token", "full_token"] {
                    if let Some(name) = row[key].as_str() {
                        result.insert(name.to_owned(), version.to_owned());
                    }
                }
            }
            Ok(result)
        }).await
    }

    async fn target_latest(
        &self,
        ctx: &ProviderContext,
        spec: &str,
        installed: Option<&Package>,
    ) -> Result<Option<Latest>> {
        let name = installed.map_or_else(|| spec.to_owned(), package_spec);
        let api = self.api(ctx).await?;
        if let Some(package) = api.as_ref().as_ref().and_then(|map| api_package(map, &name, CASK)) {
            return Ok(package.version.as_ref().map(|version| Latest {
                version: version.clone(),
                source: "Homebrew API".into(),
                checked: true,
                ..Latest::default()
            }));
        }

        let fallback = self.cli_outdated(ctx).await?;
        let version = find_cli_version(&fallback, &name).cloned()
            .or_else(|| installed.map(|package| package.record.version.clone()));
        Ok(version.map(|version| Latest {
            version,
            source: "brew outdated".into(),
            checked: true,
            ..Latest::default()
        }))
    }

    async fn cask_gate(
        &self,
        ctx: &ProviderContext,
        target: &Target,
        spec: &str,
        installed: Option<&Package>,
    ) -> Result<Option<Action>> {
        let api = self.api(ctx).await?;
        let name = installed.map_or_else(|| spec.to_owned(), package_spec);
        let artifacts = api.as_ref().as_ref()
            .and_then(|map| api_package(map, &name, true))
            .map(|package| &package.artifacts);
        let paths = cask_apps(spec, installed, artifacts);
        if ctx.force {
            if app_is_open(ctx, &paths, &target.processes).await {
                return Ok(Some(empty_action(
                    target, "update", "Close the app and run aiup again.", Some("deferred"),
                )));
            }
            return Ok(None);
        }
        let latest = self.target_latest(ctx, spec, installed).await.ok().flatten();
        let caskroom_behind = latest.as_ref().zip(installed).map(|(latest, package)| {
            version_is_greater(&latest.version, &package.record.version)
        });
        if caskroom_behind == Some(false) {
            return Ok(Some(empty_action(target, "update", "", Some("unchanged"))));
        }
        let mut all_known = true;
        if !paths.is_empty() {
            let mut any_current = false;
            for app in &paths {
                let relation = latest.as_ref().and_then(|latest| {
                    let info = read_app_info(app).ok()?;
                    Some(bundle_relation(
                        info.short_version.as_deref().unwrap_or_default(),
                        info.bundle_version.as_deref().unwrap_or_default(),
                        &latest.version,
                    ))
                });
                any_current |= matches!(relation, Some("same" | "newer"));
                all_known &= matches!(relation, Some("older" | "same" | "newer"));
            }
            if caskroom_behind == Some(true) && any_current {
                return Ok(Some(empty_action(
                    target, "update", "Already at latest version via app self-update.", Some("self-updated"),
                )));
            }
        }
        if app_is_open(ctx, &paths, &target.processes).await {
            return Ok(Some(empty_action(
                target, "update", "Close the app and run aiup again.", Some("deferred"),
            )));
        }
        if !all_known {
            return Ok(Some(empty_action(
                target, "update", "Could not confirm that the Homebrew update is newer.", Some("deferred"),
            )));
        }
        Ok(None)
    }

    async fn action(&self, ctx: &ProviderContext, target: &Target, kind: &str) -> Result<Action> {
        let spec = checked_spec(target)?;
        let (program, _) = brew_location()?;
        let lane = if is_transport_last(&target.id, spec) {
            ExecutionLane::TransportLast
        } else {
            ExecutionLane::User("brew".into())
        };
        let verb = match kind {
            "install" => "install",
            "remove" => "uninstall",
            _ => "upgrade",
        };
        let mut args = vec![verb.into()];
        let mut privilege = Privilege::None;

        if CASK {
            let inventory = self.inventory(ctx).await?;
            let installed = find_package(&inventory, spec);
            if kind == "update" {
                if let Some(mut gated) = self.cask_gate(ctx, target, spec, installed).await? {
                    gated.lane = lane;
                    return Ok(gated);
                }
            }

            let api = self.api(ctx).await?;
            let name = installed.map_or_else(|| spec.to_owned(), package_spec);
            let entry = api.as_ref().as_ref().and_then(|map| api_package(map, &name, true));
            if cask_needs_admin(spec, installed, entry) {
                if ctx.no_sudo && !platform::is_root() {
                    let mut deferred = empty_action(
                        target, kind, "This Homebrew cask requires administrator access.", Some("deferred"),
                    );
                    deferred.lane = lane;
                    return Ok(deferred);
                }
                // Only Homebrew's child installer may elevate. Brew itself must stay unprivileged.
                privilege = Privilege::HelperSudo;
            }
        }
        args.push(self.flag().into());
        args.push(spec.into());

        let mut step = make_step(program, args, privilege, 1800, format!("Homebrew {kind} {spec}"));
        step.needs_tty = privilege == Privilege::HelperSudo && ctx.interactive;
        step.env = if CASK || kind == "remove" { brew_env() } else { attestation_env(ctx).await? };
        Ok(single_step_action(target, kind, step, lane))
    }
}

impl<const CASK: bool> Provider for BrewProvider<CASK> {
    fn name(&self) -> &'static str {
        if CASK { "brew-cask" } else { "brew" }
    }

    fn is_available<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, bool> {
        Box::pin(async move { self.supported(ctx) && find_brew().is_some() })
    }

    fn installed<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Option<Installed>>> {
        Box::pin(async move {
            let spec = checked_spec(target)?;
            let inventory = self.inventory(ctx).await?;
            let Some(package) = find_package(&inventory, spec) else { return Ok(None) };
            let path = package.record.path.clone();
            let mut version = package.record.version.clone();
            let detail = if CASK {
                // Refresh the live plist on every read, even when the package inventory is cached.
                if let Some(live) = path.as_deref().filter(|path| is_app(path))
                    .and_then(|path| read_app_info(path).ok())
                    .and_then(|info| info.best_version().map(str::to_owned))
                {
                    version = live;
                }
                format!("Homebrew record: {}", package.record.version)
            } else {
                package.tap.clone()
            };
            Ok(Some(Installed { version, path, channel: self.name().into(), detail, ..Installed::default() }))
        })
    }

    fn latest<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Option<Latest>>> {
        Box::pin(async move {
            let spec = checked_spec(target)?;
            let inventory = self.inventory(ctx).await?;
            self.target_latest(ctx, spec, find_package(&inventory, spec)).await
        })
    }

    fn outdated<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, Result<HashMap<String, String>>> {
        Box::pin(async move {
            let inventory = self.inventory(ctx).await?;
            if inventory.is_empty() {
                return Ok(HashMap::new());
            }
            let api = self.api(ctx).await?;
            let mut updates = HashMap::new();
            let mut unresolved = Vec::new();

            for package in inventory.iter() {
                let spec = package_spec(package);
                let Some(entry) = api.as_ref().as_ref().and_then(|map| api_package(map, &spec, CASK)) else {
                    unresolved.push((package, spec));
                    continue;
                };
                let Some(version) = entry.version.as_deref() else { continue };
                let newer = if CASK {
                    version_is_greater(version, &package.record.version)
                } else {
                    version_cmp(version, &package.record.version).is_gt()
                };
                if newer {
                    insert_update(&mut updates, package, &spec, version);
                }
            }
            if !unresolved.is_empty() {
                let fallback = self.cli_outdated(ctx).await?;
                for (package, spec) in unresolved {
                    if let Some(version) = find_cli_version(&fallback, &spec) {
                        insert_update(&mut updates, package, &spec, version);
                    }
                }
            }
            Ok(updates)
        })
    }

    fn extras<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, Result<Vec<PackageRecord>>> {
        Box::pin(async move {
            let inventory = self.inventory(ctx).await?;
            Ok(inventory.iter().map(|package| {
                let mut record = package.record.clone();
                record.name = package_spec(package);
                if CASK {
                    if let Some(info) = record.path.as_deref().filter(|path| is_app(path))
                        .and_then(|path| read_app_info(path).ok())
                    {
                        if let Some(version) = info.best_version() {
                            record.version = version.to_owned();
                        }
                    }
                }
                record
            }).collect())
        })
    }

    fn install<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(self.action(ctx, target, "install"))
    }

    fn update<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(self.action(ctx, target, "update"))
    }

    fn remove<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(self.action(ctx, target, "remove"))
    }

    fn prefetch<'a>(&'a self, ctx: &'a ProviderContext, targets: &'a [Target]) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if !self.supported(ctx) || !ctx.config.brew_prefetch || ctx.dry_run || targets.is_empty() {
                return Ok(());
            }
            let mut args = vec!["fetch".to_owned(), self.flag().to_owned()];
            let mut seen = HashSet::new();
            // Prefetch receives the targets of actions that already have executable steps.
            for target in targets.iter().filter(|target| target.channel == self.name()) {
                let spec = checked_spec(target)?;
                if seen.insert(spec) {
                    args.push(spec.to_owned());
                }
            }
            if args.len() == 2 {
                return Ok(());
            }
            let (program, _) = brew_location()?;
            let env = if CASK { brew_env() } else { attestation_env(ctx).await? };
            let options = RunOptions {
                env: env.into_iter().collect(),
                timeout_secs: 900,
                max_bytes: BREW_READ_LIMIT,
                detach_tty: true,
                detect_prompts: false,
                ..RunOptions::default()
            };
            let output = run_command(&program, &args, &options, None).await?;
            require_brew_success("fetch", output)?;
            Ok(())
        })
    }
}

fn checked_spec(target: &Target) -> Result<&str> {
    let spec = if target.spec.is_empty() { &target.id } else { &target.spec };
    if !spec.starts_with('-') && spec.split('/').all(|part| {
        !matches!(part, "" | "." | "..")
            && part.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.@+".contains(&b))
    }) {
        Ok(spec)
    } else {
        Err(AiupError::Usage("Invalid Homebrew package name.".into()))
    }
}

fn find_brew() -> Option<PathBuf> {
    let configured = std::env::var_os("HOMEBREW_PREFIX").filter(|value| !value.is_empty()).map(PathBuf::from);
    configured.as_ref().map(|path| path.join("bin/brew")).filter(|path| path.is_file())
        .or_else(|| platform::which("brew"))
        .or_else(|| {
            let prefixes = if cfg!(target_os = "macos") {
                &["/opt/homebrew", "/usr/local"][..]
            } else {
                &["/home/linuxbrew/.linuxbrew", "/usr/local"][..]
            };
            prefixes.iter().map(|p| Path::new(p).join("bin/brew")).find(|path| path.is_file())
        })
        .or_else(|| {
            if cfg!(target_os = "linux") {
                crate::paths::home_dir().ok()
                    .map(|home| home.join(".linuxbrew/bin/brew"))
                    .filter(|path| path.is_file())
            } else {
                None
            }
        })
}

fn brew_location() -> Result<(String, PathBuf)> {
    let brew = find_brew().ok_or_else(|| AiupError::PlatformUnsupported("Homebrew is unavailable.".into()))?;
    let resolved = brew.canonicalize().unwrap_or_else(|_| brew.clone());
    let real_prefix = resolved.parent().and_then(Path::parent).unwrap_or(Path::new("."));
    let prefix = std::env::var_os("HOMEBREW_PREFIX").filter(|value| !value.is_empty()).map(PathBuf::from)
        .unwrap_or_else(|| {
            if real_prefix.file_name().and_then(|name| name.to_str()) == Some("Homebrew")
                && !real_prefix.join("Cellar").is_dir()
                && !real_prefix.join("Caskroom").is_dir()
            {
                real_prefix.parent().unwrap_or(real_prefix).to_path_buf()
            } else {
                real_prefix.to_path_buf()
            }
        });
    Ok((brew.to_string_lossy().into_owned(), prefix))
}

fn brew_env() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("HOMEBREW_NO_AUTO_UPDATE".into(), "1".into()),
        ("HOMEBREW_NO_ENV_HINTS".into(), "1".into()),
    ])
}

async fn attestation_env(ctx: &ProviderContext) -> Result<BTreeMap<String, String>> {
    let mut env = brew_env();
    if ctx.dry_run || !ctx.config.brew_attestations
        || std::env::var_os("HOMEBREW_NO_VERIFY_ATTESTATIONS").is_some_and(|value| !value.is_empty())
    {
        return Ok(env);
    }
    if std::env::var_os("HOMEBREW_GITHUB_API_TOKEN").is_some_and(|token| !token.is_empty()) {
        env.insert("HOMEBREW_VERIFY_ATTESTATIONS".into(), "1".into());
        return Ok(env);
    }
    let token: Arc<Option<String>> = ctx.memo.get_or_try_init("brew:attestation_token", || async {
        let token = if platform::which("gh").is_some() {
            run_read("gh", &["auth", "token"], 10, 8 * 1024).await.ok()
                .filter(|output| output.exit_code == 0 && !output.timed_out)
                .map(|output| output.stdout.trim().to_owned())
                .filter(|value| !value.is_empty() && !value.chars().any(char::is_whitespace))
        } else {
            None
        };
        Ok(token)
    }).await?;
    if let Some(token) = token.as_ref() {
        env.insert("HOMEBREW_VERIFY_ATTESTATIONS".into(), "1".into());
        env.insert("HOMEBREW_GITHUB_API_TOKEN".into(), token.clone());
    }
    Ok(env)
}

async fn brew_read(program: &str, args: &[&str]) -> Result<RunOutput> {
    let args: Vec<_> = args.iter().map(|arg| (*arg).to_owned()).collect();
    let options = RunOptions {
        env: brew_env().into_iter().collect(),
        timeout_secs: 60,
        max_bytes: BREW_READ_LIMIT,
        detach_tty: true,
        detect_prompts: false,
        ..RunOptions::default()
    };
    let output = run_command(program, &args, &options, None).await?;
    require_brew_success(&args[0], output)
}

fn require_brew_success(operation: &str, output: RunOutput) -> Result<RunOutput> {
    if output.timed_out {
        return Err(AiupError::Timeout(format!("Homebrew {operation} timed out.")));
    }
    if output.exit_code != 0 {
        return Err(AiupError::Other(format!("Homebrew {operation} exited with status {}.", output.exit_code)));
    }
    Ok(output)
}

fn read_json(path: &Path) -> Option<Value> {
    let mut bytes = Vec::new();
    File::open(path).ok()?.take(RECEIPT_LIMIT as u64 + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() > RECEIPT_LIMIT {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

fn children(path: &Path) -> io::Result<Vec<(String, PathBuf)>> {
    let mut folders = Vec::new();
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            if let Ok(name) = entry.file_name().into_string() {
                if !name.starts_with('.') {
                    folders.push((name, entry.path()));
                }
            }
        }
    }
    folders.sort_unstable_by(|left, right| left.0.cmp(&right.0));
    Ok(folders)
}

fn read_cellar(prefix: &Path) -> io::Result<Vec<Package>> {
    let mut packages = Vec::new();
    let empty_receipt = Value::Null;
    for (name, rack) in children(&prefix.join("Cellar"))? {
        let mut selected: Option<Package> = None;
        let mut explicit = false;
        for (version, keg) in children(&rack)? {
            let receipt = read_json(&keg.join("INSTALL_RECEIPT.json"));
            let data = receipt.as_ref().unwrap_or(&empty_receipt);
            explicit |= data["installed_on_request"].as_bool().unwrap_or(true);
            if selected.as_ref().is_some_and(|current| !version_cmp(&version, &current.record.version).is_gt()) {
                continue;
            }
            let mut package = Package::new("brew", name.clone(), version, Some(keg));
            package.tap = data["source"]["tap"].as_str().unwrap_or_default().to_owned();
            selected = Some(package);
        }
        if let Some(mut selected) = selected {
            selected.record.explicit = explicit;
            packages.push(selected);
        }
    }
    Ok(packages)
}

fn parse_formula_list(output: &str) -> Vec<Package> {
    output.lines().filter_map(|line| {
        let mut fields = line.split_whitespace();
        let spec = fields.next()?;
        let version = fields.max_by(|left, right| version_cmp(left, right))?;
        let (tap, name) = spec.rsplit_once('/').unwrap_or(("", spec));
        let mut package = Package::new("brew", name.into(), version.into(), None);
        package.tap = tap.into();
        Some(package)
    }).collect()
}

fn read_caskroom(prefix: &Path) -> io::Result<Vec<Package>> {
    let mut packages = Vec::new();
    for (token, rack) in children(&prefix.join("Caskroom"))? {
        let metadata = rack.join(".metadata");
        let versions = match children(&metadata) {
            Ok(versions) => versions,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        let Some((version, receipt_dir)) = versions.into_iter().max_by(|left, right| version_cmp(&left.0, &right.0)) else {
            continue;
        };
        let stage = rack.join(&version);
        let mut package = Package::new("brew-cask", token.clone(), version, Some(stage.clone()));
        package.apps.extend(apps_in(&stage));
        if let Some(receipt) = read_json(&metadata.join("INSTALL_RECEIPT.json")) {
            package.tap = receipt["source"]["tap"].as_str().or_else(|| receipt["tap"].as_str())
                .unwrap_or_default().to_owned();
        }
        // Each install timestamp can hold a JSON manifest or a Ruby cask receipt.
        if let Ok(timestamps) = children(&receipt_dir) {
            for (_, timestamp) in timestamps.into_iter().rev() {
                let receipts = timestamp.join("Casks");
                if let Some(data) = read_json(&receipts.join(format!("{token}.json"))) {
                    let artifacts = cask_artifacts(&data);
                    package.pkg_installer |= artifacts.pkg_installer;
                    package.apps.extend(artifacts.apps);
                    package.record.commands.extend(artifacts.commands);
                    if let Some(tap) = data["tap"].as_str().filter(|tap| !tap.is_empty()) {
                        package.tap = tap.into();
                    }
                    break;
                }
                if let Some((artifacts, tap)) = read_ruby_cask(&receipts.join(format!("{token}.rb"))) {
                    package.pkg_installer |= artifacts.pkg_installer;
                    package.apps.extend(artifacts.apps);
                    package.record.commands.extend(artifacts.commands);
                    if !tap.is_empty() {
                        package.tap = tap;
                    }
                    break;
                }
            }
        }
        package.record.commands.sort_unstable();
        package.record.commands.dedup();
        if let Some(app) = cask_apps(&token, Some(&package), None).into_iter().next() {
            package.record.path = Some(app);
        }
        packages.push(package);
    }
    Ok(packages)
}

fn read_ruby_cask(path: &Path) -> Option<(CaskArtifacts, String)> {
    let mut body = String::new();
    File::open(path).ok()?.take(RECEIPT_LIMIT as u64 + 1).read_to_string(&mut body).ok()?;
    if body.len() > RECEIPT_LIMIT {
        return None;
    }
    let mut artifacts = CaskArtifacts::default();
    let mut tap = String::new();
    for line in body.lines().map(str::trim) {
        if let Some(argument) = line.strip_prefix("app ") {
            if let Some(value) = quoted_ruby_literal(argument) {
                artifacts.apps.push(PathBuf::from(value));
            }
            if let Some((_, target)) = argument.split_once("target:") {
                if let Some(value) = quoted_ruby_literal(target.trim_start()) {
                    artifacts.apps.push(PathBuf::from(value));
                }
            }
        } else if let Some(argument) = line.strip_prefix("binary ") {
            let raw = argument.split_once("target:")
                .and_then(|(_, target)| quoted_ruby_literal(target.trim_start()))
                .or_else(|| quoted_ruby_literal(argument.trim_start()));
            if let Some(command) = raw.and_then(binary_command_name) {
                artifacts.commands.push(command);
            }
        } else if line.starts_with("pkg ") || line.starts_with("installer ") || line.starts_with("uninstall ") {
            artifacts.pkg_installer |= !line.starts_with("uninstall ") || line.contains("pkgutil:");
        } else if let Some(comment) = line.strip_prefix("# tap: ") {
            tap = comment.trim().to_owned();
        }
    }
    Some((artifacts, tap))
}

fn quoted_ruby_literal(argument: &str) -> Option<&str> {
    let quote = argument.chars().next()?;
    if !matches!(quote, '"' | '\'') {
        return None;
    }
    argument[1..].split_once(quote).map(|(value, _)| value)
}

fn binary_command_name(raw: &str) -> Option<String> {
    let name = Path::new(raw.trim()).file_name()?.to_str()?;
    (!matches!(name, "" | "." | "..")
        && !name.starts_with('-')
        && !name.contains("#{")
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.+".contains(&b)))
        .then(|| name.to_owned())
}

fn extract_binary_commands(arguments: &[Value], out: &mut Vec<String>) {
    if arguments.is_empty() {
        return;
    }
    if arguments.iter().all(Value::is_array) {
        for entry in arguments {
            if let Some(inner) = entry.as_array() {
                extract_binary_commands(inner, out);
            }
        }
        return;
    }
    if let Some(target) = arguments.iter().find_map(|arg| arg.get("target").and_then(Value::as_str)) {
        if let Some(command) = binary_command_name(target) {
            out.push(command);
        }
        return;
    }
    for raw in arguments.iter().filter_map(Value::as_str) {
        if let Some(command) = binary_command_name(raw) {
            out.push(command);
        }
    }
}

fn cask_artifacts(data: &Value) -> CaskArtifacts {
    let mut found = CaskArtifacts::default();
    if let Some(artifacts) = data["artifacts"].as_array() {
        for artifact in artifacts {
            if let Some(arguments) = artifact["app"].as_array() {
                for arg in arguments {
                    if let Some(path) = arg.as_str().or_else(|| arg["target"].as_str()) {
                        found.apps.push(PathBuf::from(path));
                    }
                }
            }
            if let Some(arguments) = artifact["binary"].as_array() {
                extract_binary_commands(arguments, &mut found.commands);
            }
            found.pkg_installer |= !artifact["pkg"].is_null() || !artifact["installer"].is_null()
                || artifact["uninstall"].as_array().is_some_and(|args| args.iter().any(|arg| !arg["pkgutil"].is_null()));
        }
    }
    found
}

fn is_app(path: &Path) -> bool {
    path.extension().and_then(|ext| ext.to_str()).is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
}

fn apps_in(path: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(path) else { return Vec::new() };
    let mut apps: Vec<_> = entries.flatten().map(|entry| entry.path())
        .filter(|path| is_app(path) && path.join("Contents/Info.plist").is_file())
        .collect();
    apps.sort_unstable();
    apps
}

fn cask_apps(spec: &str, package: Option<&Package>, api: Option<&CaskArtifacts>) -> Vec<PathBuf> {
    let token = spec.rsplit('/').next().unwrap_or(spec);
    let mut candidates = Vec::new();
    if let Some(package) = package {
        candidates.extend(package.apps.iter().cloned());
        if let Some(path) = package.record.path.as_ref().filter(|path| is_app(path)) {
            candidates.push(path.clone());
        }
    }
    if let Some(api) = api {
        candidates.extend(api.apps.iter().cloned());
    }
    candidates.push(PathBuf::from(format!("{token}.app")));
    let mut roots = vec![PathBuf::from("/Applications")];
    if let Ok(home) = crate::paths::home_dir() {
        roots.push(home.join("Applications"));
    }

    let mut apps = Vec::new();
    for candidate in candidates {
        if !is_app(&candidate) {
            continue;
        }
        if let Some(name) = candidate.file_name() {
            for root in &roots {
                let installed = root.join(name);
                if installed.join("Contents/Info.plist").is_file() {
                    apps.push(installed.canonicalize().unwrap_or(installed));
                }
            }
        }
        if candidate.is_absolute() && candidate.join("Contents/Info.plist").is_file() {
            apps.push(candidate.canonicalize().unwrap_or(candidate));
        }
    }
    apps.sort_unstable();
    apps.dedup();
    apps
}

async fn running_app_paths_cached(ctx: &ProviderContext) -> Arc<Vec<PathBuf>> {
    let collect_paths = || {
        platform::running_app_paths()
            .into_iter()
            .map(|path| path.canonicalize().unwrap_or(path))
            .collect::<Vec<_>>()
    };
    ctx.memo
        .get_or_try_init("provider:brew-cask:running_apps", || async { Ok(collect_paths()) })
        .await
        .unwrap_or_else(|_| Arc::new(collect_paths()))
}

async fn running_process_names_cached(ctx: &ProviderContext) -> Arc<Vec<String>> {
    ctx.memo
        .get_or_try_init("provider:brew-cask:running_processes", || async {
            Ok(platform::running_process_names())
        })
        .await
        .unwrap_or_else(|_| Arc::new(platform::running_process_names()))
}

async fn app_is_open(ctx: &ProviderContext, apps: &[PathBuf], processes: &[String]) -> bool {
    if !apps.is_empty() {
        let running = running_app_paths_cached(ctx).await;
        if running.iter().any(|canonical| {
            apps.iter().any(|app| canonical == app || canonical.starts_with(app))
        }) {
            return true;
        }
    }
    if !processes.is_empty() {
        let running = running_process_names_cached(ctx).await;
        if running.iter().any(|running| {
            processes.iter().any(|name| running.eq_ignore_ascii_case(name))
        }) {
            return true;
        }
    }
    false
}

fn cask_needs_admin(spec: &str, installed: Option<&Package>, entry: Option<&ApiPackage>) -> bool {
    let token = spec.rsplit('/').next().unwrap_or(spec);
    matches!(token, "tailscale-app" | "docker" | "ghostty")
        || installed.is_some_and(|package| package.pkg_installer)
        || entry.is_some_and(|package| package.artifacts.pkg_installer)
}

fn version_field(value: &Value) -> Option<&str> {
    value.as_str().map(str::trim).filter(|value| {
        !matches!(*value, "" | "-" | "latest") && value.bytes().any(|byte| byte.is_ascii_digit())
    })
}

fn build_api_index(value: &Value, cask: bool) -> Option<ApiIndex> {
    let mut packages = HashMap::new();
    for row in value.as_array()? {
        let field = if cask { "token" } else { "name" };
        let Some(name) = row[field].as_str() else { continue };
        let version = if cask {
            version_field(&row["version"]).map(str::to_owned)
        } else {
            version_field(&row["versions"]["stable"]).map(|version| {
                let revision = row["revision"].as_u64().unwrap_or(0);
                if revision == 0 { version.to_owned() } else { format!("{version}_{revision}") }
            })
        };
        let entry = ApiPackage { version, artifacts: cask_artifacts(row) };
        packages.insert(name.to_owned(), entry.clone());
        let aliases = if cask { "old_tokens" } else { "aliases" };
        if let Some(aliases) = row[aliases].as_array() {
            for alias in aliases.iter().filter_map(Value::as_str) {
                packages.entry(alias.into()).or_insert_with(|| entry.clone());
            }
        }
    }
    Some(packages)
}

fn api_package<'a>(api: &'a ApiIndex, spec: &str, cask: bool) -> Option<&'a ApiPackage> {
    let core_tap = if cask { "homebrew/cask" } else { "homebrew/core" };
    match spec.rsplit_once('/') {
        Some((tap, name)) if tap == core_tap => api.get(name),
        Some(_) => None,
        None => api.get(spec),
    }
}

fn package_spec(package: &Package) -> String {
    if matches!(package.tap.as_str(), "" | "homebrew/core" | "homebrew/cask") {
        package.record.name.clone()
    } else {
        format!("{}/{}", package.tap, package.record.name)
    }
}

fn find_package<'a>(packages: &'a [Package], spec: &str) -> Option<&'a Package> {
    let (tap, name) = spec.rsplit_once('/').unwrap_or(("", spec));
    packages.iter().find(|package| {
        package.record.name == name && (tap.is_empty() || tap == package.tap
            || (package.tap.is_empty() && matches!(tap, "homebrew/core" | "homebrew/cask")))
    })
}

fn find_cli_version<'a>(versions: &'a HashMap<String, String>, spec: &str) -> Option<&'a String> {
    versions.get(spec).or_else(|| {
        spec.rsplit_once('/').and_then(|(_, name)| versions.get(name))
    })
}

fn insert_update(updates: &mut HashMap<String, String>, package: &Package, spec: &str, version: &str) {
    updates.insert(package.record.name.clone(), version.to_owned());
    if spec != package.record.name {
        updates.insert(spec.to_owned(), version.to_owned());
    }
}
