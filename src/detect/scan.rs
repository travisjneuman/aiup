//! Local inventory sources and their cache. No discovered executable is run here.

use std::collections::{BTreeMap, HashSet};
use std::collections::hash_map::DefaultHasher;
use std::env;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tokio::task::JoinSet;

use crate::catalog::Catalog;
use crate::model::{PackageRecord, PlatformKind};
use crate::paths::{home_dir, write_private_atomic};
use crate::providers::{ProviderContext, ProviderRegistry};
use crate::timeutil::unix_secs;

use super::Inventory;

#[derive(Serialize, Deserialize)]
struct Cache<T> {
    fingerprint: u64,
    inventory: T,
}

pub(super) struct Sources {
    platform: PlatformKind,
    home: Option<PathBuf>,
    path: Option<std::ffi::OsString>,
    pub(super) path_dirs: Vec<PathBuf>,
    extra_dirs: Vec<PathBuf>,
    pub(super) npm_bin: PathBuf,
    pub(super) pnpm_home: Option<PathBuf>,
    pub(super) cargo_bin: Option<PathBuf>,
    pub(super) go_bin: Option<PathBuf>,
}

impl Sources {
    pub(super) fn new(ctx: &ProviderContext) -> Self {
        let home = home_dir().ok();
        let path = env::var_os("PATH");
        let path_dirs = path
            .as_deref()
            .into_iter()
            .flat_map(env::split_paths)
            .filter(|dir| !dir.as_os_str().is_empty())
            .collect();
        let npm_bin = ctx.paths.npm_bin();
        let pnpm_home = env_path("PNPM_HOME");
        let cargo_bin = env_path("CARGO_HOME")
            .map(|path| path.join("bin"))
            .or_else(|| home.as_ref().map(|path| path.join(".cargo/bin")));
        let go_bin = env_path("GOBIN")
            .or_else(|| home.as_ref().map(|path| path.join("go/bin")));
        let mut extra_dirs = vec![ctx.paths.local_bin.clone(), npm_bin.clone()];
        extra_dirs.extend(pnpm_home.iter().chain(&cargo_bin).chain(&go_bin).cloned());
        extra_dirs.push(ctx.paths.npm_prefix.join("bin"));
        if let Some(home) = &home {
            extra_dirs.extend([
                home.join(".local/bin"),
                home.join(".cargo/bin"),
                home.join("go/bin"),
            ]);
        }
        Self {
            platform: ctx.platform,
            home,
            path,
            path_dirs,
            extra_dirs,
            npm_bin,
            pnpm_home,
            cargo_bin,
            go_bin,
        }
    }

    fn app_dirs(&self) -> Vec<PathBuf> {
        match self.platform {
            PlatformKind::MacOs => [PathBuf::from("/Applications")]
                .into_iter()
                .chain(self.home.iter().map(|home| home.join("Applications")))
                .collect(),
            PlatformKind::Linux => [PathBuf::from("/usr/share/applications")]
                .into_iter()
                .chain(self.home.iter().map(|home| home.join(".local/share/applications")))
                .collect(),
            PlatformKind::Windows => Vec::new(),
        }
    }

    pub(super) fn fingerprint(&self, catalog: &Catalog, registry: &ProviderRegistry) -> u64 {
        let mut state = DefaultHasher::new();
        // Increment this when changing the cache's merge or on-disk format.
        1_u8.hash(&mut state);
        crate::AIUP_VERSION.hash(&mut state);
        self.platform.hash(&mut state);
        self.path.hash(&mut state);
        if self.path_dirs.iter().any(|dir| dir.is_relative()) {
            env::current_dir().ok().hash(&mut state);
        }
        for key in ["PATHEXT", "HOMEBREW_PREFIX", "XDG_DATA_HOME", "APPDATA", "LOCALAPPDATA"] {
            env::var_os(key).hash(&mut state);
        }
        for provider in registry.all() {
            provider.name().hash(&mut state);
        }
        catalog.version.hash(&mut state);
        for entry in catalog.all_for_platform(self.platform) {
            entry.id.hash(&mut state);
            entry.label.hash(&mut state);
            entry.kind.hash(&mut state);
            entry.macos_package.hash(&mut state);
            entry.commands.hash(&mut state);
            entry.aliases.hash(&mut state);
            for target in crate::engine::channels::entry_targets(entry, self.platform) {
                target.channel.hash(&mut state);
                target.spec.hash(&mut state);
            }
        }
        let system_sources: &[&str] = match self.platform {
            PlatformKind::MacOs => &[
                "/opt/homebrew/Cellar", "/opt/homebrew/Caskroom", "/usr/local/Cellar",
                "/usr/local/Caskroom",
            ],
            PlatformKind::Linux => &[
                "/var/lib/pacman/local", "/var/lib/dpkg/status", "/var/lib/rpm",
                "/usr/lib/sysimage/rpm", "/var/lib/flatpak/app", "/var/lib/snapd/state.json",
                "/home/linuxbrew/.linuxbrew/Cellar", "/home/linuxbrew/.linuxbrew/Caskroom",
                "/nix/var/nix/profiles",
            ],
            PlatformKind::Windows => &[],
        };
        let mut sources = self.app_dirs();
        sources.extend(system_sources.iter().map(PathBuf::from));
        sources.extend(self.path_dirs.iter().chain(&self.extra_dirs).cloned());
        sources.extend([self.npm_bin.join("../lib/node_modules"), self.npm_bin.join("node_modules")]);
        if let Some(prefix) = env_path("HOMEBREW_PREFIX") {
            sources.extend([prefix.join("Cellar"), prefix.join("Caskroom")]);
        }
        let cargo_root = env_path("CARGO_INSTALL_ROOT").filter(|path| path.is_absolute())
            .or_else(|| env_path("CARGO_HOME").filter(|path| path.is_absolute()))
            .or_else(|| self.home.as_ref().map(|home| home.join(".cargo")));
        if let Some(root) = cargo_root {
            sources.push(root.join(".crates2.json"));
        }
        if let Some(home) = &self.home {
            sources.extend([
                home.join(".local/share/uv/tools"), home.join(".local/share/pipx/venvs"),
                home.join(".local/share/mise/installs"), home.join(".local/share/flatpak/app"),
                home.join(".rustup/toolchains"),
                home.join("scoop/apps"),
            ]);
        }
        for source in sources {
            source.hash(&mut state);
            fs::metadata(&source)
                .and_then(|meta| meta.modified())
                .ok()
                .hash(&mut state);
        }
        state.finish()
    }
}

fn env_path(key: &str) -> Option<PathBuf> {
    env::var_os(key).filter(|value| !value.is_empty()).map(PathBuf::from)
}

pub(super) fn load_cache(ctx: &ProviderContext, fingerprint: u64) -> Option<Inventory> {
    let ttl = ctx.config.inventory_cache_ttl;
    if ttl == 0 {
        return None;
    }
    let path = ctx.paths.cache_dir.join("inventory-cache.json");
    if !fs::symlink_metadata(&ctx.paths.cache_dir).ok()?.is_dir()
        || !fs::symlink_metadata(&path).ok()?.is_file()
    {
        return None;
    }
    let file = fs::File::open(path).ok()?;
    let cache: Cache<Inventory> = serde_json::from_reader(std::io::BufReader::new(file)).ok()?;
    let age = unix_secs().checked_sub(cache.inventory.generated_at)?;
    (cache.fingerprint == fingerprint && cache.inventory.platform == ctx.platform && age < ttl)
        .then_some(cache.inventory)
}

pub(super) fn save_cache(ctx: &ProviderContext, fingerprint: u64, inventory: &Inventory) {
    if ctx.config.inventory_cache_ttl == 0 {
        return;
    }
    if let Ok(data) = serde_json::to_vec(&Cache { fingerprint, inventory }) {
        let _ = write_private_atomic(&ctx.paths.cache_dir.join("inventory-cache.json"), &data);
    }
}

pub(super) async fn packages(
    ctx: &ProviderContext,
    registry: &ProviderRegistry,
) -> (Vec<PackageRecord>, Vec<String>) {
    let mut tasks = JoinSet::new();
    for provider in registry.all() {
        let provider = provider.clone();
        let ctx = ctx.clone();
        tasks.spawn(async move {
            let name = provider.name();
            let records = if provider.is_available(&ctx).await {
                provider.extras(&ctx).await
            } else {
                Ok(Vec::new())
            };
            (name, records)
        });
    }
    let mut records = Vec::new();
    let mut warnings = Vec::new();
    while let Some(result) = tasks.join_next().await {
        match result {
            Ok((name, Ok(mut packages))) => {
                packages.retain(|package| !package.name.trim().is_empty());
                for package in &mut packages {
                    if package.manager.is_empty() {
                        package.manager = name.to_owned();
                    }
                }
                records.extend(packages);
            }
            Ok((name, Err(_))) => warnings.push(format!("Could not read {name} inventory.")),
            Err(_) => warnings.push("A provider inventory task did not finish.".to_owned()),
        }
    }
    records.sort_by(|a, b| {
        (&a.manager, &a.name, &a.path, &a.version, &a.commands)
            .cmp(&(&b.manager, &b.name, &b.path, &b.version, &b.commands))
    });
    warnings.sort();
    (records, warnings)
}

pub(super) struct Executable {
    pub(super) path: PathBuf,
    pub(super) resolved: PathBuf,
    pub(super) on_path: bool,
}

pub(super) type Commands = BTreeMap<String, Vec<Executable>>;

pub(super) fn executables(sources: &Sources) -> Commands {
    let mut commands = Commands::new();
    let mut seen_dirs = HashSet::new();
    let dirs = sources.path_dirs.iter().map(|p| (p, true))
        .chain(sources.extra_dirs.iter().map(|p| (p, false)));
    for (dir, on_path) in dirs {
        if !seen_dirs.insert(super::owners::path_key(dir)) {
            continue;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        let mut entries = entries.filter_map(|entry| entry.ok()).collect::<Vec<_>>();
        entries.sort_unstable_by_key(|entry| entry.file_name());
        for entry in entries {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let path = entry.path();
            let Some(command) = executable_name(name, &path) else {
                continue;
            };
            let resolved = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            commands.entry(command).or_default().push(Executable { path, resolved, on_path });
        }
    }
    commands
}

#[cfg(unix)]
fn executable_name(name: &str, path: &Path) -> Option<String> {
    use std::os::unix::fs::PermissionsExt;

    let meta = fs::metadata(path).ok()?;
    (meta.is_file() && meta.permissions().mode() & 0o111 != 0).then(|| name.to_owned())
}

#[cfg(windows)]
fn executable_name(name: &str, path: &Path) -> Option<String> {
    let command = super::owners::command_key(name);
    if command.len() == name.len() || command.is_empty() {
        return None;
    }
    let is_file = fs::metadata(path).map(|meta| meta.is_file())
        .or_else(|_| fs::symlink_metadata(path).map(|meta| !meta.is_dir()))
        .unwrap_or(false);
    is_file.then_some(command)
}

pub(super) struct DesktopApp {
    pub(super) name: String,
    pub(super) version: String,
    pub(super) path: Option<PathBuf>,
    pub(super) identity: String,
    pub(super) command: Option<String>,
    pub(super) owner: Option<&'static str>,
}

pub(super) fn desktop_apps(sources: &Sources) -> Vec<DesktopApp> {
    let mut apps = match sources.platform {
        PlatformKind::MacOs => scan_macos_apps(sources.app_dirs()),
        PlatformKind::Linux => scan_desktop_files(sources.app_dirs()),
        PlatformKind::Windows => scan_uninstall_entries(),
    };
    apps.sort_by(|a, b| (&a.identity, &a.name, &a.path, &a.version)
        .cmp(&(&b.identity, &b.name, &b.path, &b.version)));
    apps
}

fn scan_macos_apps(dirs: Vec<PathBuf>) -> Vec<DesktopApp> {
    use crate::platform::plist::read_app_info;
    use walkdir::WalkDir;

    let is_app = |path: &Path| path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("app"));
    let mut apps = Vec::new();
    for dir in dirs {
        for entry in WalkDir::new(dir).min_depth(1).max_depth(2).into_iter()
            .filter_entry(|entry| entry.depth() <= 1 || !entry.path().parent().is_some_and(is_app))
            .filter_map(|entry| entry.ok())
            .filter(|entry| is_app(entry.path()))
        {
            let path = entry.into_path();
            let plist = path.join("Contents/Info.plist");
            if !plist.is_file() {
                continue;
            }
            let Ok(info) = read_app_info(&plist) else {
                continue;
            };
            let version = info.best_version().unwrap_or_default().to_owned();
            let name = info.display_name.or(info.name).unwrap_or_else(|| {
                path.file_stem().unwrap_or_default().to_string_lossy().into_owned()
            });
            let identity = info.bundle_id.unwrap_or_else(|| name.clone());
            let owner = path.join("Contents/_MASReceipt/receipt").is_file().then_some("mas");
            apps.push(DesktopApp { name, version, path: Some(path), identity, command: None, owner });
        }
    }
    apps
}

fn scan_desktop_files(dirs: Vec<PathBuf>) -> Vec<DesktopApp> {
    use std::io::Read;

    let mut apps = Vec::new();
    for dir in dirs {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "desktop") || !path.is_file() {
                continue;
            }
            let mut content = String::new();
            if fs::File::open(&path).and_then(|file| file.take(128 * 1024)
                .read_to_string(&mut content)).is_err()
            {
                continue;
            }
            let group = content.lines().map(str::trim)
                .skip_while(|line| *line != "[Desktop Entry]").skip(1)
                .take_while(|line| !line.starts_with('['));
            let mut name = "";
            let mut exec = "";
            let mut hidden = false;
            let mut owner = None;
            for (key, value) in group.filter_map(|line| line.split_once('=')) {
                match key {
                    "Name" => name = value,
                    "Exec" => exec = value,
                    "Hidden" if value.eq_ignore_ascii_case("true") => hidden = true,
                    "X-Flatpak" if !value.is_empty() => owner = Some("flatpak"),
                    "X-SnapInstanceName" if !value.is_empty() => owner = Some("snap"),
                    _ => {}
                }
            }
            let Some(command) = desktop_command(exec) else { continue; };
            if name.is_empty() || hidden {
                continue;
            }
            let identity = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
            apps.push(DesktopApp {
                name: name.to_owned(), version: String::new(), path: Some(path),
                identity, command: Some(command), owner,
            });
        }
    }
    apps
}

fn desktop_command(exec: &str) -> Option<String> {
    let exec = exec.trim_start();
    let first = exec.split_whitespace().next()?;
    if matches!(first, "env" | "/usr/bin/env") {
        return exec.split_whitespace().skip(1)
            .find(|part| !part.contains('=') && !part.starts_with('-'))
            .map(|part| part.trim_matches('"').to_owned());
    }
    let program = if let Some(rest) = exec.strip_prefix('"') {
        rest.split_once('"')?.0
    } else {
        first
    };
    (!program.is_empty()).then(|| program.to_owned())
}

#[cfg(windows)]
fn scan_uninstall_entries() -> Vec<DesktopApp> {
    crate::platform::windows::read_uninstall_entries().into_iter().map(|(name, version, path)| {
        DesktopApp {
            identity: name.clone(), name, version,
            path: (!path.is_empty()).then(|| PathBuf::from(path)),
            command: None, owner: None,
        }
    }).collect()
}

#[cfg(not(windows))]
fn scan_uninstall_entries() -> Vec<DesktopApp> {
    Vec::new()
}
