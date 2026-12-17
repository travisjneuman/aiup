//! Local inventory sources and their cache. No discovered executable is run here.

use std::collections::{BTreeMap, HashSet};
use std::collections::hash_map::DefaultHasher;
use std::env;
use std::fs::{self, File};
use std::hash::{Hash, Hasher};
use std::io::{BufRead, BufReader, Read};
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
    npm_roots: Vec<PathBuf>,
    pub(super) pnpm_home: Option<PathBuf>,
    pub(super) bun_home: Option<PathBuf>,
    pub(super) cargo_bin: Option<PathBuf>,
    pub(super) cargo_home_bin: Option<PathBuf>,
    pub(super) go_bin: Option<PathBuf>,
    go_env_file: Option<PathBuf>,
}

impl Sources {
    pub(super) fn new(ctx: &ProviderContext) -> Self {
        let home = home_dir().ok();
        let path = crate::platform::original_path();
        let path_dirs: Vec<PathBuf> = path
            .as_deref()
            .into_iter()
            .flat_map(env::split_paths)
            .filter(|dir| !dir.as_os_str().is_empty())
            .collect();
        let npm_bin = ctx.paths.npm_bin();
        let npm_roots = discover_npm_roots(ctx, home.as_deref());
        let pnpm_home = default_pnpm_home(ctx.platform, home.as_deref());
        let bun_home = env_abs_path("BUN_INSTALL")
            .or_else(|| home.as_ref().map(|path| path.join(".bun")));
        let cargo_install_bin = env_abs_path("CARGO_INSTALL_ROOT").map(|path| path.join("bin"));
        let cargo_home_bin = env_abs_path("CARGO_HOME").map(|path| path.join("bin"));
        let cargo_bin = cargo_install_bin
            .clone()
            .or_else(|| cargo_home_bin.clone())
            .or_else(|| home.as_ref().map(|path| path.join(".cargo/bin")));
        let (go_bin, go_env_file) = resolve_go_bin(ctx.platform, home.as_deref());
        let mut extra_dirs = vec![ctx.paths.local_bin.clone(), npm_bin.clone()];
        extra_dirs.push(ctx.paths.npm_prefix.join("bin"));
        if let Some(dir) = env_abs_path("npm_config_global_bin_dir")
            .or_else(|| env_abs_path("NPM_CONFIG_GLOBAL_BIN_DIR"))
        {
            extra_dirs.push(dir);
        }
        if let Some(pnpm) = &pnpm_home {
            extra_dirs.push(pnpm.clone());
            extra_dirs.push(pnpm.join("bin"));
        }
        if let Some(bun) = &bun_home {
            extra_dirs.push(bun.join("bin"));
        }
        extra_dirs.extend(
            cargo_bin
                .iter()
                .chain(&cargo_home_bin)
                .chain(&go_bin)
                .cloned(),
        );
        if let Some(deno) = env_abs_path("DENO_INSTALL") {
            extra_dirs.push(deno.join("bin"));
        }
        if let Some(prefix) = env_abs_path("HOMEBREW_PREFIX") {
            extra_dirs.extend([prefix.join("bin"), prefix.join("sbin")]);
        }
        match ctx.platform {
            PlatformKind::MacOs => {
                extra_dirs.extend([
                    PathBuf::from("/opt/homebrew/bin"),
                    PathBuf::from("/opt/homebrew/sbin"),
                    PathBuf::from("/usr/local/bin"),
                ]);
            }
            PlatformKind::Linux => {
                extra_dirs.extend([
                    PathBuf::from("/home/linuxbrew/.linuxbrew/bin"),
                    PathBuf::from("/home/linuxbrew/.linuxbrew/sbin"),
                    PathBuf::from("/usr/local/bin"),
                ]);
                if let Some(home) = &home {
                    extra_dirs.push(home.join(".linuxbrew/bin"));
                }
            }
            PlatformKind::Windows => {}
        }
        if let Some(home) = &home {
            extra_dirs.extend([
                home.join(".local/bin"),
                home.join(".cargo/bin"),
                home.join("go/bin"),
                home.join(".bun/bin"),
                home.join(".deno/bin"),
                home.join(".opencode/bin"),
                home.join(".hermes/bin"),
            ]);
        }
        Self {
            platform: ctx.platform,
            home,
            path,
            path_dirs,
            extra_dirs,
            npm_bin,
            npm_roots,
            pnpm_home,
            bun_home,
            cargo_bin,
            cargo_home_bin,
            go_bin,
            go_env_file,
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
        2_u8.hash(&mut state);
        crate::AIUP_VERSION.hash(&mut state);
        self.platform.hash(&mut state);
        self.path.hash(&mut state);
        if self.path_dirs.iter().any(|dir| dir.is_relative()) {
            env::current_dir().ok().hash(&mut state);
        }
        for key in [
            "PATHEXT",
            "HOMEBREW_PREFIX",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "APPDATA",
            "LOCALAPPDATA",
            "SCOOP",
            "SCOOP_GLOBAL",
            "ChocolateyInstall",
            "ProgramData",
            "PNPM_HOME",
            "BUN_INSTALL",
            "GOPATH",
            "GOBIN",
            "GOENV",
            "PIPX_HOME",
            "MISE_DATA_DIR",
            "MISE_CONFIG_DIR",
            "UV_TOOL_DIR",
            "CARGO_HOME",
            "CARGO_INSTALL_ROOT",
            "GEM_HOME",
            "DENO_INSTALL",
            "npm_config_prefix",
            "NPM_CONFIG_PREFIX",
            "npm_config_userconfig",
            "NPM_CONFIG_USERCONFIG",
            "npm_config_globalconfig",
            "NPM_CONFIG_GLOBALCONFIG",
            "npm_config_global_dir",
            "NPM_CONFIG_GLOBAL_DIR",
            "npm_config_global_bin_dir",
            "NPM_CONFIG_GLOBAL_BIN_DIR",
        ] {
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

        let app_dirs = self.app_dirs();
        let system_sources: &[&str] = match self.platform {
            PlatformKind::MacOs => &[
                "/opt/homebrew/Cellar",
                "/opt/homebrew/Caskroom",
                "/usr/local/Cellar",
                "/usr/local/Caskroom",
            ],
            PlatformKind::Linux => &[
                "/var/lib/pacman/local",
                "/var/lib/dpkg/status",
                "/var/lib/rpm",
                "/var/lib/rpm/rpmdb.sqlite",
                "/var/lib/rpm/rpmdb.sqlite-wal",
                "/var/lib/rpm/Packages",
                "/var/lib/rpm/Packages.db",
                "/usr/lib/sysimage/rpm",
                "/usr/lib/sysimage/rpm/rpmdb.sqlite",
                "/usr/lib/sysimage/rpm/rpmdb.sqlite-wal",
                "/usr/lib/sysimage/rpm/Packages",
                "/usr/lib/sysimage/rpm/Packages.db",
                "/var/lib/flatpak/app",
                "/var/lib/snapd/state.json",
                "/home/linuxbrew/.linuxbrew/Cellar",
                "/home/linuxbrew/.linuxbrew/Caskroom",
                "/nix/var/nix/profiles",
            ],
            PlatformKind::Windows => &[],
        };
        let mut sources = app_dirs.clone();
        sources.extend(system_sources.iter().map(PathBuf::from));
        sources.extend(self.path_dirs.iter().chain(&self.extra_dirs).cloned());
        sources.extend(self.npm_roots.iter().cloned());
        if let Some(pnpm_home) = &self.pnpm_home {
            sources.push(pnpm_home.clone());
        }
        if let Some(bun_home) = &self.bun_home {
            let global = bun_home.join("install/global");
            sources.extend([
                global.clone(),
                global.join("package.json"),
                global.join("node_modules"),
            ]);
        }
        if let Some(go_env) = &self.go_env_file {
            sources.push(go_env.clone());
        }
        let mut cellar_dirs = Vec::new();
        let mut caskroom_dirs = Vec::new();
        if let Some(prefix) = env_abs_path("HOMEBREW_PREFIX") {
            let cellar = prefix.join("Cellar");
            let caskroom = prefix.join("Caskroom");
            sources.extend([cellar.clone(), caskroom.clone()]);
            cellar_dirs.push(cellar);
            caskroom_dirs.push(caskroom);
        }
        match self.platform {
            PlatformKind::MacOs => {
                cellar_dirs.extend([
                    PathBuf::from("/opt/homebrew/Cellar"),
                    PathBuf::from("/usr/local/Cellar"),
                ]);
                caskroom_dirs.extend([
                    PathBuf::from("/opt/homebrew/Caskroom"),
                    PathBuf::from("/usr/local/Caskroom"),
                ]);
            }
            PlatformKind::Linux => {
                cellar_dirs.push(PathBuf::from("/home/linuxbrew/.linuxbrew/Cellar"));
                caskroom_dirs.push(PathBuf::from("/home/linuxbrew/.linuxbrew/Caskroom"));
                if let Some(home) = &self.home {
                    let cellar = home.join(".linuxbrew/Cellar");
                    let caskroom = home.join(".linuxbrew/Caskroom");
                    sources.extend([cellar.clone(), caskroom.clone()]);
                    cellar_dirs.push(cellar);
                    caskroom_dirs.push(caskroom);
                }
            }
            PlatformKind::Windows => {}
        }
        let cargo_root = env_abs_path("CARGO_INSTALL_ROOT")
            .or_else(|| env_abs_path("CARGO_HOME"))
            .or_else(|| self.home.as_ref().map(|home| home.join(".cargo")));
        if let Some(root) = cargo_root {
            sources.push(root.join(".crates2.json"));
        }
        if let Some(uv_dir) = env_abs_path("UV_TOOL_DIR") {
            sources.push(uv_dir);
        }
        if let Some(pipx_home) = env_abs_path("PIPX_HOME") {
            sources.push(pipx_home.join("venvs"));
        }
        if let Some(mise_data) = env_abs_path("MISE_DATA_DIR") {
            sources.push(mise_data.join("installs"));
        }
        if let Some(mise_cfg) = env_abs_path("MISE_CONFIG_DIR") {
            sources.push(mise_cfg.join("config.toml"));
        }
        let mut seen = HashSet::new();
        if self.platform == PlatformKind::Windows {
            // Upgrades can change just one package directory under a stable root.
            let (user, global) = crate::providers::win_system::scoop_roots();
            for root in [user, global].into_iter().flatten() {
                let apps = root.join("apps");
                hash_package_children(&apps, Some("current"), &mut seen, &mut state);
                sources.push(apps);
            }
            if let Some(root) = crate::providers::win_system::choco_root() {
                let lib = root.join("lib");
                hash_package_children(&lib, None, &mut seen, &mut state);
                sources.push(lib);
            }
            if let Some(roaming) = env_abs_path("APPDATA")
                .or_else(|| self.home.as_ref().map(|home| home.join("AppData/Roaming")))
            {
                sources.push(roaming.join("uv/tools"));
            }
            if let Some(local) = env_abs_path("LOCALAPPDATA")
                .or_else(|| self.home.as_ref().map(|home| home.join("AppData/Local")))
            {
                sources.push(local.join("mise/installs"));
                sources.push(local.join("pipx/venvs"));
                sources.push(local.join("pipx/pipx/venvs"));
            }
            if let Some(home) = &self.home {
                sources.push(home.join("pipx/venvs"));
            }
        }
        if let Some(xdg_data) = env_abs_path("XDG_DATA_HOME") {
            sources.extend([
                xdg_data.join("uv/tools"),
                xdg_data.join("pipx/venvs"),
                xdg_data.join("mise/installs"),
                xdg_data.join("flatpak/app"),
            ]);
        }
        if let Some(xdg_config) = env_abs_path("XDG_CONFIG_HOME") {
            sources.push(xdg_config.join("mise/config.toml"));
        }
        if let Some(gem_home) = env_abs_path("GEM_HOME") {
            sources.push(gem_home.join("specifications"));
        }
        if let Some(home) = &self.home {
            sources.extend([
                home.join(".local/share/uv/tools"),
                home.join(".local/pipx/venvs"),
                home.join(".local/share/pipx/venvs"),
                home.join(".local/share/mise/installs"),
                home.join(".config/mise/config.toml"),
                home.join(".local/share/flatpak/app"),
                home.join(".rustup/toolchains"),
                home.join("scoop/apps"),
            ]);
            for ruby_root in [
                home.join(".gem/ruby"),
                home.join(".local/share/gem/ruby"),
            ] {
                if let Ok(entries) = fs::read_dir(&ruby_root) {
                    let mut versions: Vec<PathBuf> = entries
                        .flatten()
                        .filter(|entry| entry.file_type().is_ok_and(|ft| ft.is_dir()))
                        .map(|entry| entry.path().join("specifications"))
                        .collect();
                    versions.sort();
                    sources.extend(versions);
                }
            }
        }

        for source in sources {
            hash_path_meta(&source, &mut seen, &mut state);
        }

        // Scoped npm directories (@scope) change mtime on scoped package installs/updates.
        for root in &self.npm_roots {
            if let Ok(entries) = fs::read_dir(root) {
                let mut scopes: Vec<PathBuf> = entries
                    .flatten()
                    .filter(|entry| {
                        entry.file_name().to_str().is_some_and(|name| name.starts_with('@'))
                            && entry.file_type().is_ok_and(|ft| ft.is_dir())
                    })
                    .map(|entry| entry.path())
                    .collect();
                scopes.sort();
                for scope in scopes {
                    hash_path_meta(&scope, &mut seen, &mut state);
                }
            }
        }

        // pnpm global project manifests change on pnpm add/remove/update.
        let pnpm_global = env_abs_path("npm_config_global_dir")
            .or_else(|| env_abs_path("NPM_CONFIG_GLOBAL_DIR"))
            .or_else(|| self.pnpm_home.as_ref().map(|home| home.join("global")));
        if let Some(root) = pnpm_global {
            hash_pnpm_global(&root, &mut seen, &mut state);
        }

        // In-place Homebrew formula/cask upgrades mutate child dirs without touching Cellar/Caskroom mtime.
        let mut seen_brew_roots = HashSet::new();
        for dir in cellar_dirs {
            if seen_brew_roots.insert(super::owners::path_key(&dir)) {
                hash_package_children(&dir, None, &mut seen, &mut state);
            }
        }
        for dir in caskroom_dirs {
            if seen_brew_roots.insert(super::owners::path_key(&dir)) {
                hash_package_children(&dir, Some(".metadata"), &mut seen, &mut state);
            }
        }

        // macOS app self-updates mutate Contents/Info.plist without touching /Applications mtime.
        if self.platform == PlatformKind::MacOs {
            for bundle in macos_app_bundles(&app_dirs) {
                hash_path_meta(&bundle.join("Contents/Info.plist"), &mut seen, &mut state);
            }
        }

        state.finish()
    }
}

fn env_path(key: &str) -> Option<PathBuf> {
    env::var_os(key).filter(|value| !value.is_empty()).map(PathBuf::from)
}

fn env_abs_path(key: &str) -> Option<PathBuf> {
    env_path(key).filter(|path| path.is_absolute())
}

fn npm_modules_dir(prefix: &Path, platform: PlatformKind) -> PathBuf {
    if platform == PlatformKind::Windows {
        prefix.join("node_modules")
    } else {
        prefix.join("lib/node_modules")
    }
}

fn npmrc_prefix(path: &Path, home: &Path) -> Option<PathBuf> {
    if !fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let file = File::open(path).ok()?;
    BufReader::new(file.take(1024 * 1024))
        .lines()
        .map_while(std::result::Result::ok)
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
        })
        .last()
}

fn discover_npm_roots(ctx: &ProviderContext, home: Option<&Path>) -> Vec<PathBuf> {
    let mut roots = vec![npm_modules_dir(&ctx.paths.npm_prefix, ctx.platform)];
    let npm = crate::platform::which("npm");
    let node_prefix = npm.as_ref().and_then(|path| {
        path.parent().and_then(|bin| {
            if ctx.platform == PlatformKind::Windows {
                Some(bin)
            } else {
                bin.parent()
            }
        })
    });
    let configured = env_abs_path("npm_config_prefix")
        .or_else(|| env_abs_path("NPM_CONFIG_PREFIX"))
        .or_else(|| {
            let home = home?;
            let user_config = env_abs_path("npm_config_userconfig")
                .or_else(|| env_abs_path("NPM_CONFIG_USERCONFIG"))
                .unwrap_or_else(|| home.join(".npmrc"));
            npmrc_prefix(&user_config, home).or_else(|| {
                let global_config = env_abs_path("npm_config_globalconfig")
                    .or_else(|| env_abs_path("NPM_CONFIG_GLOBALCONFIG"))
                    .or_else(|| node_prefix.map(|p| p.join("etc/npmrc")))?;
                npmrc_prefix(&global_config, home)
            })
        });
    if let Some(prefix) = configured {
        roots.push(npm_modules_dir(&prefix, ctx.platform));
    } else if ctx.platform == PlatformKind::Windows {
        if let Some(roaming) = env_abs_path("APPDATA")
            .or_else(|| home.map(|p| p.join("AppData/Roaming")))
        {
            roots.push(npm_modules_dir(&roaming.join("npm"), ctx.platform));
        }
    } else if let Some(prefix) = node_prefix {
        roots.push(npm_modules_dir(prefix, ctx.platform));
        if prefix == Path::new("/usr") {
            roots.push(PathBuf::from("/usr/local/lib/node_modules"));
        }
    }
    let mut seen = HashSet::new();
    roots.retain(|root| seen.insert(super::owners::path_key(root)));
    roots
}

fn default_pnpm_home(platform: PlatformKind, home: Option<&Path>) -> Option<PathBuf> {
    env_abs_path("PNPM_HOME").or_else(|| {
        let home = home?;
        Some(match platform {
            PlatformKind::MacOs => home.join("Library/pnpm"),
            PlatformKind::Linux => env_abs_path("XDG_DATA_HOME")
                .unwrap_or_else(|| home.join(".local/share"))
                .join("pnpm"),
            PlatformKind::Windows => env_abs_path("LOCALAPPDATA")
                .unwrap_or_else(|| home.join("AppData/Local"))
                .join("pnpm"),
        })
    })
}

fn resolve_go_bin(platform: PlatformKind, home: Option<&Path>) -> (Option<PathBuf>, Option<PathBuf>) {
    let env_file = if env::var_os("GOENV").is_some_and(|value| value == "off") {
        None
    } else {
        env_abs_path("GOENV").or_else(|| {
            let home = home?;
            let base = match platform {
                PlatformKind::Windows => env_abs_path("APPDATA")
                    .unwrap_or_else(|| home.join("AppData/Roaming")),
                PlatformKind::MacOs => home.join("Library/Application Support"),
                PlatformKind::Linux => env_abs_path("XDG_CONFIG_HOME")
                    .unwrap_or_else(|| home.join(".config")),
            };
            Some(base.join("go/env"))
        })
    };
    let mut config: BTreeMap<String, String> = BTreeMap::new();
    if let Some(path) = env_file.as_deref() {
        if fs::metadata(path).is_ok_and(|meta| meta.is_file()) {
            let mut text = String::new();
            if File::open(path)
                .and_then(|file| file.take(64 * 1024).read_to_string(&mut text))
                .is_ok()
            {
                for (key, value) in text.lines().filter_map(|line| line.split_once('=')) {
                    if matches!(key, "GOBIN" | "GOPATH") {
                        config.insert(key.to_owned(), value.to_owned());
                    }
                }
            }
        }
    }
    let configured = |key: &str| {
        env::var_os(key)
            .filter(|value| !value.is_empty())
            .or_else(|| config.get(key).filter(|v| !v.is_empty()).map(std::ffi::OsString::from))
    };
    let go_bin = configured("GOBIN")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            let gopath = configured("GOPATH")?;
            env::split_paths(&gopath)
                .next()
                .filter(|path| path.is_absolute())
                .map(|root| root.join("bin"))
        })
        .or_else(|| home.map(|path| path.join("go/bin")));
    (go_bin, env_file)
}

fn hash_path_meta(path: &Path, seen: &mut HashSet<PathBuf>, state: &mut DefaultHasher) {
    if !seen.insert(super::owners::path_key(path)) {
        return;
    }
    path.hash(state);
    match fs::metadata(path) {
        Ok(meta) => {
            true.hash(state);
            meta.modified().ok().hash(state);
            meta.len().hash(state);
        }
        Err(_) => {
            false.hash(state);
        }
    }
}

fn hash_package_children(
    dir: &Path,
    marker: Option<&str>,
    seen: &mut HashSet<PathBuf>,
    state: &mut DefaultHasher,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| {
            entry.file_name().to_str().is_some_and(|name| !name.starts_with('.'))
                && entry.file_type().is_ok_and(|ft| ft.is_dir())
        })
        .map(|entry| entry.path())
        .collect();
    children.sort();
    for child in children {
        hash_path_meta(&child, seen, state);
        if let Some(marker) = marker {
            hash_path_meta(&child.join(marker), seen, state);
        }
    }
}

fn hash_pnpm_global(root: &Path, seen: &mut HashSet<PathBuf>, state: &mut DefaultHasher) {
    hash_path_meta(root, seen, state);
    hash_path_meta(&root.join("package.json"), seen, state);
    hash_path_meta(&root.join("node_modules"), seen, state);
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let mut epochs: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| {
            entry.file_type().is_ok_and(|ft| ft.is_dir())
                && entry.file_name().to_str().is_some_and(|name| {
                    let suffix = name.strip_prefix('v').unwrap_or(name);
                    !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit())
                })
        })
        .map(|entry| entry.path())
        .collect();
    epochs.sort();
    for epoch in epochs {
        hash_path_meta(&epoch, seen, state);
        hash_path_meta(&epoch.join("package.json"), seen, state);
        let nm = epoch.join("node_modules");
        if nm.is_dir() {
            hash_path_meta(&nm, seen, state);
            continue;
        }
        if let Ok(installs) = fs::read_dir(&epoch) {
            let mut manifests: Vec<PathBuf> = installs
                .flatten()
                .map(|entry| entry.path().join("package.json"))
                .filter(|path| path.is_file())
                .collect();
            manifests.sort();
            for manifest in manifests {
                hash_path_meta(&manifest, seen, state);
            }
        }
    }
}

pub(super) fn invalidate_cache(paths: &crate::paths::Paths) {
    let path = paths.cache_dir.join("inventory-cache.json");
    if fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_file()) {
        let _ = fs::remove_file(&path);
    }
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
            Ok((name, Err(err))) => warnings.push(format!(
                "Could not read {name} inventory. {}",
                crate::redact::sanitize_and_redact(&err.to_string())
            )),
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
        let dir_canonical = fs::canonicalize(dir).ok();
        let mut entries = entries.filter_map(|entry| entry.ok()).collect::<Vec<_>>();
        entries.sort_unstable_by_key(|entry| entry.file_name());
        for entry in entries {
            let file_type = entry.file_type().ok();
            if file_type.is_some_and(|ft| ft.is_dir()) {
                continue;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let path = entry.path();
            let Some(command) = executable_name(name, &path) else {
                continue;
            };
            let resolved = if cfg!(unix) && file_type.is_some_and(|ft| ft.is_file()) {
                dir_canonical
                    .as_ref()
                    .map(|base| base.join(name))
                    .unwrap_or_else(|| fs::canonicalize(&path).unwrap_or_else(|_| path.clone()))
            } else {
                fs::canonicalize(&path).unwrap_or_else(|_| path.clone())
            };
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

fn macos_app_bundles(dirs: &[PathBuf]) -> Vec<PathBuf> {
    use walkdir::WalkDir;

    let is_app = |path: &Path| path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("app"));
    let mut bundles = Vec::new();
    for dir in dirs {
        let mut it = WalkDir::new(dir).min_depth(1).max_depth(2).into_iter();
        while let Some(entry) = it.next() {
            let Ok(entry) = entry else { continue; };
            if is_app(entry.path()) {
                if entry.file_type().is_dir() {
                    it.skip_current_dir();
                }
                bundles.push(entry.into_path());
            }
        }
    }
    bundles.sort();
    bundles
}

fn scan_macos_apps(dirs: Vec<PathBuf>) -> Vec<DesktopApp> {
    use crate::platform::plist::read_app_info;

    let mut apps = Vec::new();
    for path in macos_app_bundles(&dirs) {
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
    apps
}

fn scan_desktop_files(dirs: Vec<PathBuf>) -> Vec<DesktopApp> {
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
