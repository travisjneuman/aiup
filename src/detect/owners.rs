//! Resolves ownership from installation records, executable paths, and catalog identities.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::catalog::Catalog;
use crate::engine::channels::entry_targets;
use crate::model::{CatalogEntry, PackageRecord, PlatformKind};
use crate::providers::OWNER_ORDER;
use crate::providers::lang_js::{NpmPackageCopy, npm_package_in};

use super::scan::{Commands, DesktopApp, Executable, Sources};
use super::{InventoryItem, PathShadow};

const UNMANAGED: &str = "unmanaged";

fn owner_rank(owner: &str) -> usize {
    OWNER_ORDER.iter().position(|&manager| manager == owner)
        .unwrap_or(if owner == UNMANAGED { OWNER_ORDER.len() + 1 } else { OWNER_ORDER.len() })
}

pub(super) fn path_key(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let path = path.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
        if let Some(unc) = path.strip_prefix(r"\\?\unc\") {
            return PathBuf::from(format!(r"\\{unc}"));
        }
        PathBuf::from(path.strip_prefix(r"\\?\").unwrap_or(&path))
    }
    #[cfg(not(windows))]
    path.to_path_buf()
}

fn canonical_key(path: &Path) -> PathBuf {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    path_key(&resolved)
}

fn non_empty_version(version: &str) -> Option<String> {
    let trimmed = version.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
enum NpmCopyKind {
    Managed,
    Outside(PathBuf),
}

fn npm_modules_for_record(record: &PackageRecord) -> Option<&Path> {
    let parent = record.path.as_deref()?.parent()?;
    if record.name.starts_with('@') { parent.parent() } else { Some(parent) }
}

fn npm_package_from_resolved(resolved: &Path) -> Option<(&Path, String)> {
    let root = resolved.ancestors()
        .filter(|p| p.file_name().is_some_and(|n| n == "node_modules")).last()?;
    let mut parts = resolved.strip_prefix(root).ok()?.iter();
    let first = parts.next()?.to_str()?;
    let name = if first.starts_with('@') {
        format!("{first}/{}", parts.next()?.to_str()?)
    } else {
        first.to_owned()
    };
    Some((root, name))
}

fn same_copy_owner(
    owner_a: &str,
    scope_a: Option<&NpmCopyKind>,
    owner_b: &str,
    scope_b: Option<&NpmCopyKind>,
) -> bool {
    if !same_owner(owner_a, owner_b) {
        return false;
    }
    if owner_a == "npm" && owner_b == "npm" {
        match (scope_a, scope_b) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        }
    } else {
        true
    }
}

fn display_copy_owner(owner: &str, scope: Option<&NpmCopyKind>, distinguish_managed: bool) -> String {
    if owner == "npm" {
        match scope {
            Some(NpmCopyKind::Outside(_)) => return "outside npm".to_owned(),
            Some(NpmCopyKind::Managed) if distinguish_managed => return "managed npm".to_owned(),
            _ => {}
        }
    }
    owner.to_owned()
}

struct NpmIndex<'a> {
    managed_prefix: PathBuf,
    managed_modules: PathBuf,
    by_package_dir: HashMap<PathBuf, &'a NpmPackageCopy>,
    windows_shims: HashMap<(PathBuf, String), &'a NpmPackageCopy>,
}

impl<'a> NpmIndex<'a> {
    fn new(npm_copies: &'a [NpmPackageCopy], sources: &Sources, platform: PlatformKind) -> Self {
        let mut index = Self {
            managed_prefix: path_key(&sources.npm_prefix),
            managed_modules: canonical_key(&sources.managed_npm_modules),
            by_package_dir: HashMap::new(),
            windows_shims: HashMap::new(),
        };
        for copy in npm_copies {
            let Some(path) = copy.record.path.as_deref().filter(|p| p.is_absolute()) else {
                continue;
            };
            index.by_package_dir.entry(canonical_key(path)).or_insert(copy);
            if platform == PlatformKind::Windows {
                let Some(dir) = npm_modules_for_record(&copy.record).and_then(Path::parent) else {
                    continue;
                };
                for command in &copy.record.commands {
                    let key = (path_key(dir), command_key(command));
                    index.windows_shims.entry(key).and_modify(|old| {
                        if (!copy.managed, &copy.record.name) < (!old.managed, &old.record.name) {
                            *old = copy;
                        }
                    }).or_insert(copy);
                }
            }
        }
        index
    }

    fn scope_for_modules(&self, root: &Path) -> NpmCopyKind {
        let root = path_key(root);
        let parent = root.parent().unwrap_or(&root);
        let prefix = if parent.file_name().is_some_and(|name| name == "lib") {
            parent.parent().unwrap_or(parent)
        } else {
            parent
        };
        if prefix == self.managed_prefix || root == self.managed_modules {
            NpmCopyKind::Managed
        } else {
            NpmCopyKind::Outside(prefix.to_path_buf())
        }
    }

    fn scope_for_copy(&self, copy: &NpmPackageCopy) -> NpmCopyKind {
        if copy.managed { NpmCopyKind::Managed } else { self.scope_for_record(&copy.record) }
    }

    fn scope_for_record(&self, record: &PackageRecord) -> NpmCopyKind {
        npm_modules_for_record(record)
            .map(|root| self.scope_for_modules(root))
            .unwrap_or(NpmCopyKind::Managed)
    }

    fn match_executable(&self, copy: &Executable, cmd: &str, platform: PlatformKind) -> Option<&'a NpmPackageCopy> {
        // The scanner already resolved symlinks. A Unix bin directory alone proves nothing.
        let resolved = path_key(&copy.resolved);
        if let Some(found) = resolved.ancestors().find_map(|dir| self.by_package_dir.get(dir)) {
            return Some(*found);
        }
        if platform == PlatformKind::Windows && is_cmd_shim(&resolved) {
            for path in [&copy.resolved, &copy.path] {
                let key = (path_key(path.parent()?), cmd.to_owned());
                if let Some(found) = self.windows_shims.get(&key) {
                    return Some(*found);
                }
            }
        }
        None
    }
}

fn is_cmd_shim(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("cmd"))
}

fn windows_npm_shim(
    path: &Path,
    cmd: &str,
    entry: Option<&CatalogEntry>,
) -> Option<PackageRecord> {
    let root = path.parent()?.join("node_modules");
    if let Some(entry) = entry {
        for target in entry_targets(entry, PlatformKind::Windows) {
            if target.channel == "npm" {
                if let Some(record) = npm_package_in(&root, &target.spec) {
                    if record.commands.is_empty() || record.commands.iter().any(|name| command_key(name) == cmd) {
                        return Some(record);
                    }
                }
            }
        }
    }
    npm_package_in(&root, cmd)
        .filter(|record| record.commands.iter().any(|name| command_key(name) == cmd))
}

#[cfg(windows)]
fn windows_pathext() -> &'static [String] {
    static PATHEXT: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    PATHEXT.get_or_init(|| {
        let pathext = std::env::var("PATHEXT").unwrap_or_default();
        let parsed: Vec<String> = pathext
            .split(';')
            .map(str::trim)
            .filter_map(|part| part.strip_prefix('.'))
            .filter(|part| !part.is_empty())
            .map(str::to_ascii_lowercase)
            .collect();
        if parsed.is_empty() {
            vec![
                "exe".to_owned(),
                "com".to_owned(),
                "cmd".to_owned(),
                "bat".to_owned(),
            ]
        } else {
            parsed
        }
    })
}

pub(super) fn command_key(command: &str) -> String {
    #[cfg(windows)]
    {
        let command = command.to_ascii_lowercase();
        let Some((stem, ext)) = command.rsplit_once('.') else { return command; };
        let recognized = windows_pathext().iter().any(|part| part == ext);
        if recognized { stem.to_owned() } else { command }
    }
    #[cfg(not(windows))]
    command.to_owned()
}

fn name_key(name: &str) -> String {
    name.chars().filter(|ch| ch.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

fn normalize_python(name: &str) -> String {
    let base = name.split(['[', '=', '<', '>', '~', '!', '@', ' ']).next().unwrap_or(name);
    base.split(['-', '_', '.'])
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
        .to_ascii_lowercase()
}

fn package_key(owner: &str, name: &str) -> String {
    if matches!(owner, "pipx" | "uv") {
        return normalize_python(name);
    }
    let name = match owner {
        "apt" => name.split(':').next().unwrap_or(name),
        "scoop" | "pacman" | "aur" => name.rsplit('/').next().unwrap_or(name),
        "flatpak" => {
            let name = name.split_once(':').map_or(name, |(_, rest)| rest);
            name.strip_prefix("app/").unwrap_or(name).split('/').next().unwrap_or(name)
        }
        "snap" => name.split_whitespace().next().unwrap_or(name),
        "nix" => name.split_once('#').map_or(name, |(_, attr)| attr),
        "brew" => name.strip_prefix("homebrew/core/").unwrap_or(name),
        "brew-cask" => name.strip_prefix("homebrew/cask/").unwrap_or(name),
        _ => name,
    };
    name.to_ascii_lowercase()
}

fn same_owner(a: &str, b: &str) -> bool {
    owner_family(a) == owner_family(b)
}

fn owner_family(owner: &str) -> &str {
    if owner == "aur" { "pacman" } else { owner }
}

fn catalog_commands(entry: &CatalogEntry) -> impl Iterator<Item = &str> {
    entry.commands.iter().map(String::as_str)
}

fn is_app_entry(entry: &CatalogEntry) -> bool {
    matches!(entry.kind.as_str(), "app" | "brew-cask")
        && !matches!(
            entry.category.as_str(),
            "coding-agents" | "community-agents" | "adapters" | "media-tools" | "llm-utils"
        )
        && !entry.id.ends_with("-cli")
        && !entry.macos_package.ends_with("-cli")
}

type IdentityIndex<K> = HashMap<K, Option<usize>>;

fn index_identity<K: Eq + std::hash::Hash>(index: &mut IdentityIndex<K>, key: K, id: usize) {
    index.entry(key).and_modify(|entry| {
        if *entry != Some(id) {
            *entry = None;
        }
    }).or_insert(Some(id));
}

struct CatalogClaims<'a> {
    entries: &'a [CatalogEntry],
    packages: IdentityIndex<(String, String)>,
    commands: IdentityIndex<String>,
    apps: IdentityIndex<String>,
}

impl<'a> CatalogClaims<'a> {
    fn new(catalog: &'a Catalog, platform: PlatformKind) -> Self {
        let mut index = Self {
            entries: &catalog.entries, packages: HashMap::new(),
            commands: HashMap::new(), apps: HashMap::new(),
        };
        for (id, entry) in catalog.entries.iter().enumerate() {
            let targets = entry_targets(entry, platform);
            if targets.is_empty() {
                continue;
            }
            for target in targets {
                let spec = package_key(&target.channel, &target.spec);
                let key = (target.channel, spec);
                index_identity(&mut index.packages, key, id);
            }
            for command in catalog_commands(entry) {
                index_identity(&mut index.commands, command_key(command), id);
            }
            if is_app_entry(entry) {
                let label = entry.label.split(':').next().unwrap_or(&entry.label);
                let app_names = [entry.id.as_str(), label]
                    .into_iter()
                    .chain(entry.id.strip_suffix("-app"))
                    .chain(entry.aliases.iter().map(String::as_str))
                    .chain(
                        (!entry.macos_package.is_empty())
                            .then(|| {
                                Path::new(&entry.macos_package)
                                    .file_stem()
                                    .and_then(|stem| stem.to_str())
                            })
                            .flatten(),
                    );
                for name in app_names {
                    let key = name_key(name);
                    if !key.is_empty() {
                        index_identity(&mut index.apps, key, id);
                    }
                }
            }
        }
        index
    }

    fn package(&self, package: &PackageRecord) -> Option<usize> {
        let name = package_key(&package.manager, &package.name);
        let key = (package.manager.clone(), name.clone());
        self.packages.get(&key).copied().flatten()
            .or_else(|| {
                let other = match package.manager.as_str() {
                    "pacman" => "aur",
                    "aur" => "pacman",
                    _ => return None,
                };
                self.packages.get(&(other.to_owned(), name)).copied().flatten()
            })
            .or_else(|| {
                let mut matches = package.commands.iter()
                    .filter_map(|cmd| self.commands.get(&command_key(cmd)).copied().flatten());
                let first = matches.next()?;
                matches.all(|id| id == first).then_some(first)
            })
    }

    fn app(&self, app: &DesktopApp) -> Option<usize> {
        [app.identity.as_str(), app.name.as_str()]
            .into_iter()
            .chain(app.path.as_deref().and_then(Path::file_stem).and_then(|stem| stem.to_str()))
            .find_map(|name| self.apps.get(&name_key(name)).copied().flatten())
    }
}

struct PackageClaims<'a> {
    by_path: HashMap<PathBuf, Vec<&'a PackageRecord>>,
    by_command: HashMap<String, Vec<&'a PackageRecord>>,
    app_names: HashMap<String, Vec<&'a PackageRecord>>,
    by_catalog_owner: HashMap<usize, HashMap<&'a str, Vec<&'a PackageRecord>>>,
}

impl<'a> PackageClaims<'a> {
    fn new(packages: &'a [PackageRecord], catalog: &CatalogClaims<'_>) -> Self {
        let mut index = Self {
            by_path: HashMap::new(), by_command: HashMap::new(), app_names: HashMap::new(),
            by_catalog_owner: HashMap::new(),
        };
        for record in packages {
            if let Some(path) = record.path.as_deref().filter(|path| path.is_absolute()) {
                let raw_key = path_key(path);
                if let Ok(resolved) = fs::canonicalize(path) {
                    let resolved = path_key(&resolved);
                    if resolved != raw_key {
                        index.by_path.entry(resolved).or_default().push(record);
                    }
                }
                index.by_path.entry(raw_key).or_default().push(record);
            }
            for command in &record.commands {
                index.by_command.entry(command_key(command)).or_default().push(record);
            }
            index.app_names.entry(name_key(&record.name)).or_default().push(record);
            if record.manager == "mas" && !record.description.is_empty() {
                index.app_names.entry(name_key(&record.description)).or_default().push(record);
            }
            if record.manager == "winget" {
                if let Some((_, name)) = record.name.split_once('.') {
                    index.app_names.entry(name_key(name)).or_default().push(record);
                }
            }
            if record.path.is_none() {
                if let Some(id) = catalog.package(record) {
                    index.by_catalog_owner.entry(id).or_default()
                        .entry(owner_family(&record.manager)).or_default().push(record);
                }
            }
        }
        index
    }

    fn at_path(&self, path: &Path, exact: bool, command: Option<&str>) -> Option<&'a PackageRecord> {
        self.at_path_filtered(path, exact, command, false)
    }

    fn at_path_non_npm(&self, path: &Path, command: Option<&str>) -> Option<&'a PackageRecord> {
        self.at_path_filtered(path, false, command, true)
    }

    fn at_path_filtered(
        &self,
        path: &Path,
        exact: bool,
        command: Option<&str>,
        skip_npm: bool,
    ) -> Option<&'a PackageRecord> {
        let key = path_key(path);
        let mut ancestors = key.ancestors();
        let path_records = ancestors.next().and_then(|p| self.by_path.get(p));
        if let Some(records) = path_records {
            if let Some(record) = best_package(records.iter().copied().filter(|record| !skip_npm || record.manager != "npm")) {
                return Some(record);
            }
        }
        if exact {
            return None;
        }
        // A shared prefix only identifies a package if the package also declares the command.
        ancestors.filter_map(|p| self.by_path.get(p).map(|records| (p, records))).find_map(|(path, records)| {
            best_package(records.iter().copied().filter(|record| {
                (!skip_npm || record.manager != "npm")
                    && (command.is_some_and(|cmd| record.commands.iter().any(|name| command_key(name) == cmd))
                        || is_brew_install_path(path, &record.manager))
            }))
        })
    }

    fn command(&self, cmd: &str, owner: &str) -> Option<&'a PackageRecord> {
        let records = self.by_command.get(cmd)?;
        best_package(records.iter().copied().filter(|record| same_owner(&record.manager, owner)))
    }

    fn catalog_command(&self, id: usize, owner: &str) -> Option<&'a PackageRecord> {
        let records = self.by_catalog_owner.get(&id)?.get(owner_family(owner))?;
        best_package(records.iter().copied())
    }

    fn app(&self, app: &DesktopApp, platform: PlatformKind) -> Option<&'a PackageRecord> {
        let path = app.path.as_deref();
        let exact = path.and_then(|p| self.at_path(p, true, None).or_else(|| {
            self.at_path(&fs::canonicalize(p).ok()?, true, None)
        }));
        if exact.is_some() {
            return exact;
        }
        let names = [app.identity.as_str(), app.name.as_str()].into_iter()
            .chain(path.and_then(Path::file_stem).and_then(|stem| stem.to_str()));
        for name in names {
            let Some(records) = self.app_names.get(&name_key(name)) else { continue; };
            let mut records = records.iter().copied().filter(|record| {
                if let Some(owner) = app.owner {
                    return record.manager == owner;
                }
                match platform {
                    PlatformKind::MacOs if record.manager == "brew-cask" => {
                        path.is_some_and(|path| path.starts_with("/Applications"))
                            && record.path.as_ref().is_none_or(|p| p.extension().is_none_or(|ext| ext != "app"))
                    }
                    PlatformKind::Windows => {
                        matches!(record.manager.as_str(), "winget" | "scoop" | "choco" | "appx")
                            && (path.is_none() || record.path.is_none())
                            && (app.version.is_empty() || record.version.is_empty() || app.version == record.version)
                    }
                    _ => false,
                }
            });
            if let Some(first) = records.next() {
                if records.all(|record| record.manager == first.manager && record.name == first.name) {
                    return Some(first);
                }
            }
        }
        None
    }
}

fn is_brew_install_path(path: &Path, owner: &str) -> bool {
    if path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("app")) {
        return true;
    }
    let name = match owner {
        "brew" => "/Cellar/",
        "brew-cask" => "/Caskroom/",
        _ => return false,
    };
    path.to_string_lossy().split_once(name).is_some_and(|(_, tail)| tail.contains('/'))
}

fn best_package<'a>(records: impl Iterator<Item = &'a PackageRecord>) -> Option<&'a PackageRecord> {
    records.min_by_key(|record| (owner_rank(&record.manager), !record.explicit, record.name.as_str()))
}

pub(super) fn linux_system_manager() -> Option<&'static str> {
    [
        ("/var/lib/pacman/local", "pacman"), ("/var/lib/dpkg/status", "apt"),
        ("/etc/zypp", "zypper"), ("/usr/lib/sysimage/rpm", "dnf"), ("/var/lib/rpm", "dnf"),
    ].into_iter().find_map(|(path, owner)| Path::new(path).exists().then_some(owner))
}

struct OwnerPaths<'a> {
    sources: &'a Sources,
    system: Option<&'static str>,
}

impl OwnerPaths<'_> {
    fn guess(&self, cmd: &str, path: &Path) -> Option<&'static str> {
        let key = path_key(path);
        let matches_dir = |dir: Option<&Path>| dir.is_some_and(|p| key.starts_with(path_key(p)));
        let normalized = key.to_string_lossy().replace('\\', "/");
        let path_str = normalized.as_str();
        let cargo_name = || if matches!(cmd, "rustup" | "cargo" | "rustc" | "rustdoc" | "rustfmt"
            | "cargo-clippy" | "clippy-driver" | "cargo-fmt" | "rust-analyzer" | "rust-gdb" | "rust-lldb") {
            "rustup"
        } else {
            "cargo"
        };
        let owner = if path_str.contains("/Caskroom/") {
            "brew-cask"
        } else if path_str.contains("/Cellar/")
            || ((path_str.starts_with("/opt/homebrew/") || path_str.contains("/.linuxbrew/"))
                && !path_str.contains("/node_modules/")) {
            "brew"
        } else if path_str.starts_with("/nix/store/") || path_str.contains("/.nix-profile/") {
            "nix"
        } else if path_str.contains("/flatpak/") {
            "flatpak"
        } else if path_str.starts_with("/snap/") || path_str.starts_with("/var/lib/snapd/snap/") {
            "snap"
        } else if path_str.contains("/winget/") {
            "winget"
        } else if path_str.contains("/scoop/") {
            "scoop"
        } else if path_str.contains("/chocolatey/") {
            "choco"
        } else if path_str.contains("/mise/") || path_str.contains("/.mise/") {
            "mise"
        } else if path_str.contains("/uv/tools/")
            || (matches!(cmd, "uv" | "uvx") && path_str.contains("/.local/bin/"))
        {
            "uv"
        } else if path_str.contains("/pipx/") || path_str.contains("/.local/pipx/") {
            "pipx"
        } else if matches_dir(self.sources.pnpm_home.as_deref())
            || (path_str.contains("/pnpm/") && !path_str.contains("/node_modules/"))
            || path_str.contains("/node_modules/.pnpm/") {
            if matches!(cmd, "pnpm" | "pn" | "pnpx" | "pnx")
                && !path_str.contains("/node_modules/") && !path_str.contains("/global/")
            {
                "vendor"
            } else {
                "pnpm"
            }
        } else if matches_dir(self.sources.bun_home.as_deref()) || path_str.contains("/.bun/")
            || path_str.contains("/bun/install/global/") {
            if matches!(cmd, "bun" | "bunx") && !path_str.contains("/install/global/") {
                "vendor"
            } else {
                "bun"
            }
        } else if path_str.contains("/node_modules/")
            || (cfg!(windows) && (matches_dir(Some(&self.sources.npm_bin))
                || path_str.contains("/appdata/roaming/npm/"))) {
            "npm"
        } else if path_str.contains("/.rustup/") {
            "rustup"
        } else if matches_dir(self.sources.cargo_bin.as_deref())
            || matches_dir(self.sources.cargo_home_bin.as_deref()) || path_str.contains("/.cargo/bin/") {
            cargo_name()
        } else if matches_dir(self.sources.go_bin.as_deref()) || path_str.contains("/go/bin/") {
            "go"
        } else if path_str.contains("/.gem/") || path_str.contains("/gems/") {
            "gem"
        } else if ["/.opencode/bin/", "/.deno/bin/", "/.local/share/claude/versions/", "/.hermes/"]
            .iter().any(|prefix| path_str.contains(prefix)) {
            "vendor"
        } else if path_str.to_ascii_lowercase().starts_with("/applications/screenpipe.app/") {
            "screenpipe-dmg"
        } else {
            return None;
        };
        Some(owner)
    }

    fn owner(&self, cmd: &str, executable: &Executable) -> &'static str {
        // Snap and Flatpak launchers can resolve to shared executable stubs.
        let launcher = self.guess(cmd, &executable.path);
        launcher.filter(|owner| matches!(*owner, "snap" | "flatpak"))
            .or_else(|| self.guess(cmd, &executable.resolved))
            .or(launcher.filter(|owner| cfg!(windows) || *owner != "npm"))
            .or_else(|| {
                ["/bin", "/sbin", "/usr/bin", "/usr/sbin"].iter()
                    .any(|dir| executable.path.parent() == Some(Path::new(dir)))
                    .then_some(self.system).flatten()
            })
            .unwrap_or(UNMANAGED)
    }
}

struct Candidate {
    item: InventoryItem,
    active: bool,
    path_index: Option<usize>,
    npm_scope: Option<NpmCopyKind>,
}

struct Rows<'a> {
    index: CatalogClaims<'a>,
    catalog: BTreeMap<usize, Vec<Candidate>>,
    extras: Vec<InventoryItem>,
}

impl Rows<'_> {
    fn add(
        &mut self,
        id: Option<usize>,
        mut item: InventoryItem,
        active: bool,
        path_index: Option<usize>,
        npm_scope: Option<NpmCopyKind>,
    ) {
        if let Some(id) = id {
            let entry = &self.index.entries[id];
            item.catalog_id = Some(entry.id.clone());
            self.catalog.entry(id).or_default().push(Candidate { item, active, path_index, npm_scope });
        } else {
            self.extras.push(item);
        }
    }

    fn finish(self) -> (Vec<InventoryItem>, Vec<PathShadow>) {
        let mut items = self.extras;
        let mut duplicates = Vec::new();
        for (id, mut candidates) in self.catalog {
            let entry = &self.index.entries[id];
            candidates.sort_by(|a, b| {
                let npm_rank = |scope: Option<&NpmCopyKind>| match scope {
                    Some(NpmCopyKind::Outside(_)) => 1_u8,
                    _ => 0_u8,
                };
                (
                    !a.active,
                    a.path_index.unwrap_or(usize::MAX),
                    !a.item.managed,
                    owner_rank(&a.item.owner),
                    npm_rank(a.npm_scope.as_ref()),
                    a.item.version.is_empty(),
                    &a.item.id,
                )
                    .cmp(&(
                        !b.active,
                        b.path_index.unwrap_or(usize::MAX),
                        !b.item.managed,
                        owner_rank(&b.item.owner),
                        npm_rank(b.npm_scope.as_ref()),
                        b.item.version.is_empty(),
                        &b.item.id,
                    ))
            });
            let mut channels: Vec<Candidate> = Vec::new();
            for candidate in candidates {
                if let Some(previous) = channels.iter_mut().find(|row| {
                    same_copy_owner(
                        &row.item.owner,
                        row.npm_scope.as_ref(),
                        &candidate.item.owner,
                        candidate.npm_scope.as_ref(),
                    )
                }) {
                    if previous.item.version.is_empty() {
                        previous.item.version = candidate.item.version;
                    }
                    if previous.item.path.is_none() {
                        previous.item.path = candidate.item.path;
                    }
                    previous.item.managed |= candidate.item.managed;
                    if previous.npm_scope.is_none() {
                        previous.npm_scope = candidate.npm_scope;
                    }
                } else {
                    channels.push(candidate);
                }
            }
            let has_outside_npm = channels
                .iter()
                .any(|row| matches!(row.npm_scope, Some(NpmCopyKind::Outside(_))));
            let mut managed = channels.iter().filter(|row| row.item.owner != UNMANAGED);
            if let Some(winner) = managed.next() {
                for alternate in managed {
                    // The public finding type uses empty paths for package-only records.
                    duplicates.push(PathShadow {
                        command: entry.id.clone(),
                        winner_path: winner.item.path.clone().unwrap_or_default(),
                        winner_owner: display_copy_owner(
                            &winner.item.owner,
                            winner.npm_scope.as_ref(),
                            has_outside_npm,
                        ),
                        winner_version: non_empty_version(&winner.item.version),
                        shadowed_path: alternate.item.path.clone().unwrap_or_default(),
                        shadowed_owner: display_copy_owner(
                            &alternate.item.owner,
                            alternate.npm_scope.as_ref(),
                            has_outside_npm,
                        ),
                        shadowed_version: non_empty_version(&alternate.item.version),
                    });
                }
            }
            let Some(first) = channels.into_iter().next() else { continue; };
            let mut item = first.item;
            item.id.clone_from(&entry.id);
            item.name.clone_from(&entry.label);
            item.kind = "catalog".to_owned();
            item.commands.extend(entry.commands.iter().cloned());
            item.commands.sort();
            item.commands.dedup();
            items.push(item);
        }
        items.sort_by(|a, b| (&a.kind, &a.id).cmp(&(&b.kind, &b.id)));
        items.dedup_by(|a, b| a.id == b.id && a.kind == b.kind);
        (items, duplicates)
    }
}

struct PathCopy {
    path: PathBuf,
    resolved: PathBuf,
    owner: String,
    version: String,
    npm_scope: Option<NpmCopyKind>,
}

fn resolve_executable(
    copy: &Executable,
    cmd: &str,
    command_id: Option<usize>,
    receipts: &PackageClaims<'_>,
    npm_index: &NpmIndex<'_>,
    heuristics: &OwnerPaths<'_>,
    catalog: &CatalogClaims<'_>,
    platform: PlatformKind,
) -> (String, Option<PackageRecord>, Option<NpmCopyKind>) {
    if let Some(pkg) = receipts
        .at_path_non_npm(&copy.path, Some(cmd))
        .or_else(|| receipts.at_path_non_npm(&copy.resolved, Some(cmd)))
    {
        return (pkg.manager.clone(), Some(pkg.clone()), None);
    }
    if let Some(found) = npm_index.match_executable(copy, cmd, platform) {
        return ("npm".to_owned(), Some(found.record.clone()), Some(npm_index.scope_for_copy(found)));
    }
    let guessed = heuristics.owner(cmd, copy);
    if guessed == "npm" {
        if let Some((root, name)) = npm_package_from_resolved(&copy.resolved) {
            return ("npm".to_owned(), npm_package_in(root, &name), Some(npm_index.scope_for_modules(root)));
        }
    }
    if platform == PlatformKind::Windows && matches!(guessed, "npm" | UNMANAGED) && is_cmd_shim(&copy.resolved) {
        let entry = command_id.map(|id| &catalog.entries[id]);
        if let Some(record) = windows_npm_shim(&copy.resolved, cmd, entry) {
            let scope = npm_index.scope_for_record(&record);
            return ("npm".to_owned(), Some(record), Some(scope));
        }
    }
    if guessed == "npm" {
        let scope = copy.resolved.parent().map(|dir| npm_index.scope_for_modules(&dir.join("node_modules")));
        return ("npm".to_owned(), None, scope);
    }
    let pkg = receipts
        .command(cmd, guessed)
        .or_else(|| command_id.and_then(|id| receipts.catalog_command(id, guessed)));
    let owner = pkg.map(|record| record.manager.as_str()).unwrap_or(guessed);
    (owner.to_owned(), pkg.cloned(), None)
}

pub(super) fn merge(
    catalog: &Catalog,
    platform: PlatformKind,
    sources: &Sources,
    packages: &[PackageRecord],
    npm_copies: &[NpmPackageCopy],
    commands: Commands,
    apps: Vec<DesktopApp>,
) -> (Vec<InventoryItem>, Vec<PathShadow>, Vec<PathShadow>) {
    let heuristics = OwnerPaths { sources, system: (platform == PlatformKind::Linux).then(linux_system_manager).flatten() };
    let mut rows = Rows {
        index: CatalogClaims::new(catalog, platform), catalog: BTreeMap::new(), extras: Vec::new(),
    };
    let receipts = PackageClaims::new(packages, &rows.index);
    let npm_index = NpmIndex::new(npm_copies, sources, platform);
    for package in packages {
        let id = rows.index.package(package);
        let npm_scope = (package.manager == "npm").then(|| npm_index.scope_for_record(package));
        rows.add(id, InventoryItem {
            id: format!("pkg:{}:{}", package.manager, package.name), name: package.name.clone(),
            kind: "package".to_owned(), owner: package.manager.clone(), version: package.version.clone(),
            path: package.path.clone(), commands: package.commands.clone(), managed: true, catalog_id: None,
        }, false, None, npm_scope);
    }
    for copy in npm_copies {
        let Some(id) = rows.index.package(&copy.record) else {
            continue;
        };
        let scope = npm_index.scope_for_copy(copy);
        let scope_tag = match &scope {
            NpmCopyKind::Managed => "managed".to_owned(),
            NpmCopyKind::Outside(prefix) => format!("outside:{}", prefix.display()),
        };
        rows.add(Some(id), InventoryItem {
            id: format!("pkg:npm:{}:{scope_tag}", copy.record.name), name: copy.record.name.clone(),
            kind: "package".to_owned(), owner: copy.record.manager.clone(), version: copy.record.version.clone(),
            path: copy.record.path.clone(), commands: copy.record.commands.clone(), managed: true, catalog_id: None,
        }, false, None, Some(scope));
    }
    let mut shadows = Vec::new();
    let mut active_paths: HashMap<String, (String, Option<PackageRecord>, Option<NpmCopyKind>)> = HashMap::new();
    for (cmd, copies) in commands {
        let on_path_paths: Vec<PathBuf> = copies
            .iter()
            .filter(|copy| copy.on_path)
            .map(|copy| copy.path.clone())
            .collect();
        // On Unix, scan order already matches the user's original PATH.
        // On Windows, platform lookup resolves PATHEXT precedence within each directory.
        #[cfg(windows)]
        let lookup = if on_path_paths.len() > 1 {
            crate::platform::which_all(&cmd)
        } else {
            Vec::new()
        };
        #[cfg(not(windows))]
        let lookup = if on_path_paths.len() > 1 {
            on_path_paths.clone()
        } else {
            Vec::new()
        };
        let path_order: HashMap<PathBuf, usize> = if !lookup.is_empty() {
            lookup.iter().enumerate().map(|(idx, path)| (path_key(path), idx)).collect()
        } else {
            on_path_paths.iter().enumerate().map(|(idx, path)| (path_key(path), idx)).collect()
        };
        let winner = lookup
            .first()
            .or_else(|| on_path_paths.first())
            .map(|path| path_key(path));
        let mut seen = HashSet::new();
        let mut path_copies = HashMap::new();
        let command_id = rows.index.commands.get(&cmd).copied().flatten();
        for copy in copies {
            let key = path_key(&copy.path);
            let resolved = path_key(&copy.resolved);
            let (owner, package, npm_scope) = resolve_executable(
                &copy, &cmd, command_id, &receipts, &npm_index, &heuristics, &rows.index, platform,
            );
            let active = winner.as_ref() == Some(&key);
            let path_index = copy.on_path.then(|| path_order.get(&key).copied()).flatten();
            let version = package.as_ref().map(|p| p.version.clone()).unwrap_or_default();
            if active {
                active_paths.insert(cmd.clone(), (owner.clone(), package.clone(), npm_scope.clone()));
            }
            if !lookup.is_empty() && copy.on_path {
                path_copies.insert(key, PathCopy {
                    path: copy.path.clone(),
                    resolved: resolved.clone(),
                    owner: owner.clone(),
                    version: version.clone(),
                    npm_scope: npm_scope.clone(),
                });
            }
            if !seen.insert((resolved, owner.clone(), npm_scope.clone())) && !active {
                continue;
            }
            let id = package.as_ref().and_then(|pkg| rows.index.package(pkg)).or(command_id);
            if id.is_some() || package.is_none() {
                rows.add(id, InventoryItem {
                    id: format!("detected:command:{cmd}:{}", copy.path.display()), name: cmd.clone(),
                    kind: "detected".to_owned(), owner: owner.clone(),
                    version,
                    path: Some(copy.path), commands: vec![cmd.clone()],
                    managed: package.is_some() || (id.is_some() && owner != UNMANAGED), catalog_id: None,
                }, active, path_index, npm_scope);
            }
        }
        let Some((first, rest)) = lookup.split_first() else { continue; };
        let Some(first_copy) = path_copies.get(&path_key(first)) else { continue; };
        let cmd_has_outside_npm = lookup
            .iter()
            .filter_map(|path| path_copies.get(&path_key(path)))
            .any(|copy| matches!(copy.npm_scope, Some(NpmCopyKind::Outside(_))));
        let mut seen = HashSet::from([&first_copy.resolved]);
        for other_copy in rest.iter().filter_map(|path| path_copies.get(&path_key(path))) {
            if seen.insert(&other_copy.resolved)
                && !same_copy_owner(
                    &first_copy.owner,
                    first_copy.npm_scope.as_ref(),
                    &other_copy.owner,
                    other_copy.npm_scope.as_ref(),
                )
            {
                shadows.push(PathShadow {
                    command: cmd.clone(),
                    winner_path: first_copy.path.clone(),
                    winner_owner: display_copy_owner(
                        &first_copy.owner,
                        first_copy.npm_scope.as_ref(),
                        cmd_has_outside_npm,
                    ),
                    winner_version: non_empty_version(&first_copy.version),
                    shadowed_path: other_copy.path.clone(),
                    shadowed_owner: display_copy_owner(
                        &other_copy.owner,
                        other_copy.npm_scope.as_ref(),
                        cmd_has_outside_npm,
                    ),
                    shadowed_version: non_empty_version(&other_copy.version),
                });
            }
        }
    }
    for app in apps {
        let exec = app.command.as_deref().map(Path::new);
        let command = exec.and_then(Path::file_name).and_then(|cmd| cmd.to_str()).map(command_key);
        let command_id = command.as_ref().and_then(|cmd| rows.index.commands.get(cmd)).copied().flatten();
        let launcher = exec.filter(|_| app.owner.is_none()).zip(command.as_deref()).and_then(|(path, cmd)| {
            if !path.is_absolute() {
                return active_paths.get(cmd).cloned();
            }
            let copy = Executable {
                path: path.to_path_buf(), resolved: fs::canonicalize(path).ok()?, on_path: false,
            };
            Some(resolve_executable(
                &copy, cmd, command_id, &receipts, &npm_index, &heuristics, &rows.index, platform,
            ))
        });
        let package = receipts.app(&app, platform).cloned()
            .or_else(|| launcher.as_ref().and_then(|(_, package, _)| package.clone()));
        let id = package.as_ref().and_then(|pkg| rows.index.package(pkg)).or_else(|| rows.index.app(&app))
            .or_else(|| launcher.as_ref().and(command_id));
        if id.is_none() && package.is_some() {
            continue;
        }
        let is_screenpipe_app = platform == PlatformKind::MacOs
            && id.is_some_and(|idx| {
                let entry = &rows.index.entries[idx];
                entry.id == "screenpipe" && entry.kind == "app"
            })
            && app.path.as_deref().is_some_and(|path| {
                path.parent() == Some(Path::new("/Applications"))
                    && path.file_name().and_then(|name| name.to_str())
                        .is_some_and(|name| name.eq_ignore_ascii_case("screenpipe.app"))
            });
        let owner = package.as_ref().map(|record| record.manager.as_str()).or(app.owner)
            .or_else(|| launcher.as_ref().map(|(owner, _, _)| owner.as_str()))
            .or_else(|| is_screenpipe_app.then_some("screenpipe-dmg"))
            .unwrap_or(UNMANAGED);
        let npm_scope = (owner == "npm").then(|| {
            package.as_ref().map(|pkg| npm_index.scope_for_record(pkg))
                .or_else(|| launcher.as_ref().and_then(|(_, _, scope)| scope.clone()))
        }).flatten();
        rows.add(id, InventoryItem {
            id: format!("detected:app:{}:{}:{}", app.identity,
                app.path.as_deref().unwrap_or_else(|| Path::new("")).display(), app.version),
            name: app.name, kind: "detected".to_owned(), owner: owner.to_owned(),
            version: app.version, path: app.path, commands: command.into_iter().collect(),
            managed: package.is_some() || (id.is_some() && owner != UNMANAGED), catalog_id: None,
        }, false, None, npm_scope);
    }
    let (items, duplicates) = rows.finish();
    (items, shadows, duplicates)
}
