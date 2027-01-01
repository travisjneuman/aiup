//! Tool environments, language package managers, and editor extensions.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use serde_json::Value;

use super::{
    BoxFuture, Provider, ProviderContext, empty_action, format_bulk_count, probe_command_version,
};
use super::lang_js::{checked_latest, env_path, executable_in, read_json, read_text, spec, step_action};
use crate::error::Result;
use crate::model::{Action, ExecutionLane, Installed, Latest, PackageRecord, PlatformKind, Target};
use crate::paths::Paths;
use crate::platform::{self, proc::{RunOptions, run_command, run_read}};
use crate::versions;

const INVENTORY_LIMIT: usize = 8 * 1024 * 1024;
const READ_TIMEOUT: u64 = 30;

pub fn providers() -> Vec<Arc<dyn Provider>> {
    vec![
        Arc::new(PackageProvider::Uv),
        Arc::new(PackageProvider::Pipx),
        Arc::new(PackageProvider::Cargo),
        Arc::new(RustupProvider),
        Arc::new(GoProvider),
        Arc::new(PackageProvider::Gem),
        Arc::new(MiseProvider),
        Arc::new(VscodeExtProvider),
    ]
}

fn package_record(manager: &str, name: &str, version: &str) -> PackageRecord {
    PackageRecord {
        manager: manager.to_owned(),
        name: name.to_owned(),
        version: version.to_owned(),
        explicit: true,
        ..PackageRecord::default()
    }
}

fn as_installed(record: &PackageRecord) -> Installed {
    Installed {
        version: record.version.clone(),
        path: record.path.clone(),
        channel: record.manager.clone(),
        ..Installed::default()
    }
}

fn bulk_target(target: &Target) -> bool {
    target.is_bulk || spec(target) == "*"
}

fn bulk_installed(channel: &str, count: usize, singular: &str, plural: &str, path: Option<PathBuf>) -> Installed {
    let count = u32::try_from(count).unwrap_or(u32::MAX);
    Installed {
        version: format_bulk_count(count, singular, plural),
        path,
        channel: channel.to_owned(),
        bulk_count: Some(count),
        bulk_unit_singular: Some(singular.to_owned()),
        bulk_unit_plural: Some(plural.to_owned()),
        ..Installed::default()
    }
}

fn unavailable(target: &Target, kind: &str, manager: &str) -> Action {
    empty_action(target, kind, format!("{manager} is unavailable."), Some("skipped"))
}

async fn read_cli(program: &Path, args: &[&str], timeout: u64) -> Option<String> {
    let output = run_read(program.to_str()?, args, timeout, INVENTORY_LIMIT).await.ok()?;
    (output.exit_code == 0).then_some(output.stdout)
}

async fn read_in_home(program: &Path, args: &[&str], timeout: u64, env: Vec<(String, String)>) -> Option<String> {
    let args = args.iter().map(ToString::to_string).collect::<Vec<_>>();
    let opts = RunOptions {
        cwd: Some(Paths::home_dir().ok()?),
        env,
        timeout_secs: timeout,
        max_bytes: INVENTORY_LIMIT,
        ..RunOptions::default()
    };
    let output = run_command(program.to_str()?, &args, &opts, None).await.ok()?;
    (output.exit_code == 0).then_some(output.stdout)
}

fn plain_name(name: &str) -> bool {
    name.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn python_name(spec: &str) -> &str {
    spec.split(['[', '=', '<', '>', '~', '!', '@', ' ']).next().unwrap_or_default()
}

fn normalize_python(name: &str) -> String {
    name.split(['-', '_', '.']).filter(|part| !part.is_empty()).collect::<Vec<_>>().join("-").to_ascii_lowercase()
}

pub(super) fn uv_tools_root(platform: PlatformKind) -> Option<PathBuf> {
    env_path("UV_TOOL_DIR").or_else(|| {
        let home = Paths::home_dir().ok()?;
        let base = if platform == PlatformKind::Windows {
            env_path("APPDATA").unwrap_or_else(|| home.join("AppData/Roaming"))
        } else {
            env_path("XDG_DATA_HOME").unwrap_or_else(|| home.join(".local/share"))
        };
        Some(base.join("uv/tools"))
    })
}

pub(super) fn uv_bin_dir() -> Option<PathBuf> {
    env_path("UV_TOOL_BIN_DIR").or_else(|| env_path("XDG_BIN_HOME"))
        .or_else(|| env_path("XDG_DATA_HOME").and_then(|data| data.parent().map(|p| p.join("bin"))))
        .or_else(|| Paths::home_dir().ok().map(|home| home.join(".local/bin")))
}

fn cargo_home() -> Option<PathBuf> {
    env_path("CARGO_HOME").or_else(|| Paths::home_dir().ok().map(|home| home.join(".cargo")))
}

fn cargo_root() -> Option<PathBuf> {
    env_path("CARGO_INSTALL_ROOT").or_else(cargo_home)
}

fn rust_program(name: &str) -> Option<PathBuf> {
    platform::which(name)
        .or_else(|| executable_in(&cargo_home()?.join("bin"), name))
        .or_else(|| executable_in(&cargo_root()?.join("bin"), name))
}

type Packages = BTreeMap<String, PackageRecord>;

#[derive(Clone, Copy)]
enum PackageProvider {
    Uv,
    Pipx,
    Cargo,
    Gem,
}

impl PackageProvider {
    fn program(self) -> Option<PathBuf> {
        match self {
            Self::Uv => platform::which("uv").or_else(|| executable_in(&uv_bin_dir()?, "uv")),
            Self::Cargo => rust_program("cargo"),
            Self::Pipx | Self::Gem => platform::which(self.name()),
        }
    }

    fn package_name(self, target: &Target) -> &str {
        match self {
            Self::Uv | Self::Pipx => python_name(spec(target)),
            Self::Cargo | Self::Gem => spec(target),
        }
    }

    fn lookup_key(self, target: &Target) -> String {
        let name = self.package_name(target);
        match self {
            Self::Uv | Self::Pipx => normalize_python(name),
            Self::Cargo | Self::Gem => name.to_owned(),
        }
    }

    async fn packages(self, ctx: &ProviderContext) -> Result<Arc<Packages>> {
        let key = format!("provider:{}:packages", self.name());
        ctx.memo.get_or_try_init(&key, || async {
            let packages = match self {
                Self::Uv => self.uv_packages(ctx).await,
                Self::Cargo => cargo_packages(),
                Self::Pipx => match self.program() {
                    Some(path) => read_cli(&path, &["list", "--json"], READ_TIMEOUT).await
                        .map(|text| pipx_packages(&text)).unwrap_or_default(),
                    None => Packages::new(),
                },
                Self::Gem => gem_user_packages(ctx).await.unwrap_or_default(),
            };
            Ok(packages)
        }).await
    }

    async fn uv_packages(self, ctx: &ProviderContext) -> Packages {
        let mut packages = Packages::new();
        if let Some(root) = uv_tools_root(ctx.platform) {
            for entry in fs::read_dir(root).into_iter().flatten().flatten() {
                let Ok(name) = entry.file_name().into_string() else { continue };
                if !plain_name(&name) || !entry.path().join("uv-receipt.toml").is_file() {
                    continue;
                }
                let site_dirs = if ctx.platform == PlatformKind::Windows {
                    vec![entry.path().join("Lib/site-packages")]
                } else {
                    fs::read_dir(entry.path().join("lib")).into_iter().flatten().flatten()
                        .filter(|python| python.file_name().to_string_lossy().starts_with("python"))
                        .map(|python| python.path().join("site-packages")).collect()
                };
                let key = normalize_python(&name);
                let version = site_dirs.iter().find_map(|site| python_dist_version(site, &key)).unwrap_or_default();
                let mut record = package_record(self.name(), &name, &version);
                record.path = Some(entry.path());
                packages.insert(key, record);
            }
        }
        if packages.is_empty() {
            if let Some(uv) = self.program() {
                if let Some(text) = read_cli(&uv, &["tool", "list"], READ_TIMEOUT).await {
                    for line in text.lines().filter(|line| !line.starts_with(char::is_whitespace)) {
                        let mut words = line.split_whitespace();
                        let (Some(name), Some(version)) = (words.next(), words.next()) else { continue };
                        if plain_name(name) && version.starts_with('v') && words.next().is_none() {
                            packages.insert(normalize_python(name), package_record(self.name(), name, &version[1..]));
                        }
                    }
                }
            }
        }
        packages
    }

    async fn change(self, ctx: &ProviderContext, target: &Target, kind: &str) -> Result<Action> {
        let name = self.package_name(target);
        let Some(mut program) = self.program() else { return Ok(unavailable(target, kind, self.name())) };
        if matches!(self, Self::Gem) && bulk_target(target) && kind == "update" {
            let packages = self.packages(ctx).await?;
            let mut args = vec!["update".into(), "--user-install".into()];
            args.extend(packages.values().filter(|record| record.explicit).map(|record| record.name.clone()));
            if args.len() == 2 {
                return Ok(empty_action(target, kind, "There are no user-installed gems to update.", Some("skipped")));
            }
            return Ok(step_action(target, kind, self.name(), &program, args));
        }
        if !plain_name(name) {
            return Ok(empty_action(target, kind, "Expected a package name.", Some("skipped")));
        }
        let args = match (self, kind) {
            (Self::Uv, "update") if name == "uv" => vec!["self".into(), "update".into()],
            (Self::Uv, "update") => vec!["tool".into(), "upgrade".into(), normalize_python(name)],
            (Self::Uv, "remove") if name == "uv" => {
                return Ok(empty_action(target, kind, "Remove uv through the installer that owns it.", Some("skipped")));
            }
            (Self::Uv, "remove") => vec!["tool".into(), "uninstall".into(), normalize_python(name)],
            (Self::Uv, _) => {
                let mut args = vec!["tool".into(), "install".into()];
                match name {
                    "open-webui" | "rapid-mlx" | "browser-use" => args.extend(["--python".into(), "3.12".into()]),
                    "serena-agent" => args.extend(["--python".into(), "3.13".into()]),
                    _ => {}
                }
                let package = match spec(target) {
                    "markitdown" => "markitdown[all]",
                    "mlx-audio" => "mlx-audio[all]",
                    requested => requested,
                };
                if !safe_python_spec(name, package) {
                    return Ok(empty_action(target, kind, "Expected a PyPI package name with optional extras.", Some("skipped")));
                }
                args.push(package.to_owned());
                args
            }
            (Self::Pipx, "update" | "remove") => {
                let packages = self.packages(ctx).await?;
                let Some(package) = packages.get(&self.lookup_key(target)) else {
                    return Ok(empty_action(target, kind, "This pipx environment is unavailable.", Some("skipped")));
                };
                vec![if kind == "update" { "upgrade" } else { "uninstall" }.into(), package.name.clone()]
            }
            (Self::Pipx, _) => {
                if !safe_python_spec(name, spec(target)) {
                    return Ok(empty_action(target, kind, "Expected a PyPI package name with optional extras.", Some("skipped")));
                }
                vec!["install".into(), spec(target).to_owned()]
            }
            (Self::Cargo, "remove") => vec!["uninstall".into(), name.into()],
            (Self::Cargo, _) => {
                if kind == "update" && self.packages(ctx).await?.get(name).is_some_and(|p| !p.explicit) {
                    return Ok(empty_action(target, kind, "This crate was installed from a Git or local source.", Some("skipped")));
                }
                if let Some(binstall) = rust_program("cargo-binstall") {
                    program = binstall;
                    vec!["--no-confirm".into(), "--locked".into(), "--disable-strategies".into(), "quick-install".into(), name.into()]
                } else {
                    vec!["install".into(), "--locked".into(), name.into()]
                }
            }
            (Self::Gem, "remove") => {
                if bulk_target(target) || !self.packages(ctx).await?.contains_key(name) {
                    return Ok(empty_action(target, kind, "This gem is not installed in your user gem directory.", Some("skipped")));
                }
                vec!["uninstall".into(), name.into(), "--user-install".into(), "--executables".into(), "--all".into()]
            }
            (Self::Gem, "update") => vec!["update".into(), name.into(), "--user-install".into()],
            (Self::Gem, _) => vec!["install".into(), name.into(), "--user-install".into()],
        };
        Ok(step_action(target, kind, self.name(), &program, args))
    }
}

fn safe_python_spec(name: &str, spec: &str) -> bool {
    if spec == name {
        return true;
    }
    spec.strip_prefix(name).and_then(|extras| extras.strip_prefix('['))
        .and_then(|extras| extras.strip_suffix(']'))
        .is_some_and(|extras| extras.split(',').all(plain_name))
}

fn python_dist_version(site: &Path, normalized: &str) -> Option<String> {
    fs::read_dir(site).ok()?.flatten().find_map(|entry| {
        let filename = entry.file_name();
        let folder = filename.to_str()?.strip_suffix(".dist-info")?;
        let (name, version) = folder.rsplit_once('-')?;
        (normalize_python(name) == normalized).then(|| version.to_owned())
    })
}

fn pipx_packages(text: &str) -> Packages {
    fn path_from_json(value: &Value) -> Option<PathBuf> {
        value.as_str().or_else(|| value.get("__Path__").and_then(Value::as_str))
            .map(PathBuf::from).filter(|path| path.is_absolute())
    }
    let Ok(data) = serde_json::from_str::<Value>(text) else { return Packages::new() };
    let Some(venvs) = data.get("venvs").and_then(Value::as_object) else { return Packages::new() };
    venvs.iter().filter_map(|(name, data)| {
        if !plain_name(name) { return None }
        let info = data.get("metadata")?.get("main_package")?;
        let version = info.get("package_version")?.as_str()?;
        let mut record = package_record("pipx", name, version);
        record.path = info.get("app_paths").and_then(Value::as_array)
            .and_then(|paths| paths.iter().find_map(path_from_json));
        record.commands = info.get("apps").and_then(Value::as_array).into_iter().flatten()
            .filter_map(Value::as_str).map(str::to_owned).collect();
        Some((normalize_python(name), record))
    }).collect()
}

fn cargo_packages() -> Packages {
    let Some(root) = cargo_root() else { return Packages::new() };
    let Some(data) = read_json(&root.join(".crates2.json"), INVENTORY_LIMIT as u64) else { return Packages::new() };
    let Some(installs) = data.get("installs").and_then(Value::as_object) else { return Packages::new() };
    installs.iter().filter_map(|(key, data)| {
        let (name, tail) = key.split_once(' ')?;
        let (version, source) = tail.split_once(" (")?;
        let mut record = package_record("cargo", name, version);
        record.explicit = source.starts_with("registry+") || source.starts_with("sparse+");
        record.commands = data.get("bins").and_then(Value::as_array).into_iter().flatten()
            .filter_map(Value::as_str).map(str::to_owned).collect();
        let bin = root.join("bin");
        record.path = record.commands.iter().find_map(|cmd| executable_in(&bin, cmd));
        Some((name.to_owned(), record))
    }).collect()
}

async fn gem_user_dir(ctx: &ProviderContext) -> Result<Arc<Option<PathBuf>>> {
    ctx.memo.get_or_try_init("gem:user_dir", || async {
        let Some(ruby) = platform::which("ruby") else { return Ok(None) };
        let Some(raw) = read_cli(&ruby, &["-e", "print Gem.user_dir"], READ_TIMEOUT).await else {
            return Ok(None);
        };
        let dir = PathBuf::from(raw.trim());
        Ok(dir.is_absolute().then_some(dir))
    }).await
}

fn gem_user_env(user_dir: &Path) -> Vec<(String, String)> {
    let value = user_dir.to_string_lossy().into_owned();
    vec![("GEM_HOME".into(), value.clone()), ("GEM_PATH".into(), value)]
}

async fn gem_user_packages(ctx: &ProviderContext) -> Option<Packages> {
    let gem = platform::which("gem")?;
    let user_dir = gem_user_dir(ctx).await.ok()?;
    let user_dir = user_dir.as_ref().as_deref()?;
    let listed = read_in_home(&gem, &["list", "--local"], READ_TIMEOUT, gem_user_env(user_dir)).await?;
    let names: HashSet<&str> = listed.lines().filter_map(|line| line.trim().split_once(" ("))
        .map(|(name, _)| name).filter(|name| plain_name(name)).collect();
    static GEMSPEC_RE: OnceLock<regex_lite::Regex> = OnceLock::new();
    static GEM_EXEC_RE: OnceLock<regex_lite::Regex> = OnceLock::new();
    static GEM_QUOTED_RE: OnceLock<regex_lite::Regex> = OnceLock::new();
    static GEM_DEP_RE: OnceLock<regex_lite::Regex> = OnceLock::new();
    let gemspec = GEMSPEC_RE.get_or_init(|| {
        regex_lite::Regex::new(r"^(.+?)-(\d[^-]*)(?:-.+)?\.gemspec$").expect("valid gemspec pattern")
    });
    let mut specs: BTreeMap<String, (String, PathBuf)> = BTreeMap::new();
    for entry in fs::read_dir(user_dir.join("specifications")).into_iter().flatten().flatten() {
        let filename = entry.file_name();
        let Some(captures) = filename.to_str().and_then(|name| gemspec.captures(name)) else { continue };
        let (name, version) = (&captures[1], &captures[2]);
        if names.contains(name) && specs.get(name).is_none_or(|(current, _)| versions::version_cmp(version, current).is_gt()) {
            specs.insert(name.to_owned(), (version.to_owned(), entry.path()));
        }
    }
    let executables = GEM_EXEC_RE.get_or_init(|| {
        regex_lite::Regex::new(r"\.executables\s*=\s*\[([^\]]*)\]").expect("valid gem executables pattern")
    });
    let quoted = GEM_QUOTED_RE.get_or_init(|| {
        regex_lite::Regex::new(r#"["']([^"']+)["']"#).expect("valid gem quoted pattern")
    });
    let dependency = GEM_DEP_RE.get_or_init(|| {
        regex_lite::Regex::new(r#"\.add_(?:runtime_)?dependency\s*\(?\s*(?:%q<([^>]+)>|"([^"]+)"|'([^']+)')"#)
            .expect("valid gem dependency pattern")
    });
    let mut packages = Packages::new();
    let mut needed = HashSet::new();
    for (name, (version, file)) in specs {
        let text = read_text(&file, 256 * 1024).unwrap_or_default();
        let mut record = package_record("gem", &name, &version);
        record.commands = executables.captures(&text).map(|capture| {
            quoted.captures_iter(&capture[1]).map(|command| command[1].to_owned()).filter(|name| plain_name(name)).collect()
        }).unwrap_or_default();
        record.path = record.commands.iter().find_map(|command| executable_in(&user_dir.join("bin"), command))
            .or_else(|| Some(user_dir.join("gems")));
        needed.extend(dependency.captures_iter(&text).filter_map(|capture| {
            (1..=3).find_map(|index| capture.get(index)).map(|name| name.as_str().to_owned())
        }).filter(|dependency| dependency != &name));
        packages.insert(name, record);
    }
    for record in packages.values_mut() {
        record.explicit = !record.commands.is_empty() || !needed.contains(&record.name);
    }
    Some(packages)
}

async fn gem_outdated(ctx: &ProviderContext) -> Result<Arc<Option<HashMap<String, String>>>> {
    ctx.memo.get_or_try_init("provider:gem:outdated", || async {
        let Some(gem) = platform::which("gem") else { return Ok(None) };
        let user_dir = gem_user_dir(ctx).await?;
        let Some(user_dir) = user_dir.as_ref().as_deref() else { return Ok(None) };
        let Some(rows) = read_in_home(&gem, &["outdated"], 60, gem_user_env(user_dir)).await else {
            return Ok(None);
        };
        Ok(Some(rows.lines().filter_map(|line| {
            let (name, versions) = line.trim().split_once(" (")?;
            let (_, latest) = versions.strip_suffix(')')?.split_once(" < ")?;
            let latest = latest.trim();
            (plain_name(name) && !latest.is_empty()).then(|| (name.to_owned(), latest.to_owned()))
        }).collect()))
    }).await
}

async fn gem_registry_latest(ctx: &ProviderContext, name: &str) -> Result<Arc<Option<String>>> {
    let key = format!("gem:latest:{name}");
    ctx.memo.get_or_try_init(&key, || async {
        let data: Value = ctx.net.get_json_cached(
            &format!("https://rubygems.org/api/v1/versions/{name}/latest.json"),
            ctx.net.default_timeout_secs(), ctx.net.default_max_bytes(),
        ).await?;
        Ok(data.get("version").and_then(Value::as_str)
            .filter(|version| *version != "unknown").map(str::to_owned))
    }).await
}

pub(super) async fn pypi_latest_memo(ctx: &ProviderContext, name: &str) -> Result<Option<String>> {
    let key = format!("pypi:latest:{}", normalize_python(name));
    Ok(ctx.memo.get_or_try_init(&key, || async { ctx.net.pypi_latest(name).await })
        .await?
        .as_ref()
        .clone())
}

async fn crates_latest_memo(ctx: &ProviderContext, name: &str) -> Result<Option<String>> {
    let key = format!("crates:latest:{name}");
    Ok(ctx.memo.get_or_try_init(&key, || async { ctx.net.crates_latest(name).await })
        .await?
        .as_ref()
        .clone())
}

impl Provider for PackageProvider {
    fn name(&self) -> &'static str {
        match self { Self::Uv => "uv", Self::Pipx => "pipx", Self::Cargo => "cargo", Self::Gem => "gem" }
    }

    fn is_available<'a>(&'a self, _: &'a ProviderContext) -> BoxFuture<'a, bool> {
        Box::pin(async move { self.program().is_some() })
    }

    fn installed<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Option<Installed>>> {
        Box::pin(async move {
            if matches!(self, Self::Uv) && self.package_name(target) == "uv" {
                let Some(path) = self.program() else { return Ok(None) };
                let version = ctx
                    .memo
                    .get_or_try_init("provider:uv:self_version", || async {
                        Ok(probe_command_version(&path.to_string_lossy(), &["--version"], 10)
                            .await
                            .unwrap_or_default())
                    })
                    .await?
                    .as_ref()
                    .clone();
                return Ok(Some(Installed { version, path: Some(path), channel: self.name().into(), ..Installed::default() }));
            }
            let packages = self.packages(ctx).await?;
            if matches!(self, Self::Gem) && bulk_target(target) {
                let count = packages.values().filter(|record| record.explicit).count();
                return Ok((count > 0).then(|| bulk_installed(self.name(), count, "gem", "gems", self.program())));
            }
            Ok(packages.get(&self.lookup_key(target)).map(as_installed))
        })
    }

    fn latest<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Option<Latest>>> {
        Box::pin(async move {
            let name = self.package_name(target);
            if !plain_name(name) { return Ok(None) }
            match self {
                Self::Uv | Self::Pipx => Ok(checked_latest(pypi_latest_memo(ctx, name).await?, "PyPI")),
                Self::Cargo => Ok(checked_latest(crates_latest_memo(ctx, name).await?, "crates.io")),
                Self::Gem => {
                    let outdated = gem_outdated(ctx).await?;
                    if let Some(rows) = outdated.as_ref() {
                        if let Some(latest) = rows.get(name) {
                            return Ok(checked_latest(Some(latest.clone()), "gem outdated"));
                        }
                        if let Some(installed) = self.packages(ctx).await?.get(name) {
                            return Ok(checked_latest(Some(installed.version.clone()), "gem outdated"));
                        }
                    }
                    Ok(checked_latest(gem_registry_latest(ctx, name).await?.as_ref().clone(), "RubyGems.org"))
                }
            }
        })
    }

    fn outdated<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, Result<HashMap<String, String>>> {
        Box::pin(async move {
            match self {
                Self::Gem => Ok(gem_outdated(ctx).await?.as_ref().clone().unwrap_or_default()),
                _ => Ok(HashMap::new()),
            }
        })
    }

    fn extras<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, Result<Vec<PackageRecord>>> {
        Box::pin(async move {
            Ok(self.packages(ctx).await?.values().filter(|record| record.explicit).cloned().collect())
        })
    }

    fn prefetch<'a>(&'a self, ctx: &'a ProviderContext, targets: &'a [Target]) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if !targets.is_empty() {
                self.packages(ctx).await?;
            }
            Ok(())
        })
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

struct RustupProvider;

async fn rustup_toolchains(ctx: &ProviderContext) -> Result<Arc<Vec<String>>> {
    ctx.memo.get_or_try_init("provider:rustup:toolchains", || async {
        let output = match rust_program("rustup") {
            Some(path) => read_cli(&path, &["toolchain", "list"], READ_TIMEOUT).await.unwrap_or_default(),
            None => String::new(),
        };
        Ok(output.lines().filter(|line| line.trim() != "no installed toolchains")
            .filter_map(|line| line.split_whitespace().next())
            .filter(|name| plain_name(name)).map(str::to_owned).collect())
    }).await
}

async fn rustup_toolchain_info(ctx: &ProviderContext, name: &str) -> Result<(Option<PathBuf>, String)> {
    let root = env_path("RUSTUP_HOME").or_else(|| Paths::home_dir().ok().map(|home| home.join(".rustup")));
    let path = root.map(|root| root.join("toolchains").join(name));
    let key = format!("provider:rustup:version:{name}");
    let version = ctx.memo.get_or_try_init(&key, || async {
        let rustc = path.as_ref().and_then(|path| executable_in(&path.join("bin"), "rustc"));
        let version = match rustc {
            Some(rustc) => probe_command_version(&rustc.to_string_lossy(), &["--version"], 10).await.unwrap_or_default(),
            None => String::new(),
        };
        Ok(version)
    }).await?;
    Ok((path, version.as_ref().clone()))
}

fn rustup_bulk(target: &Target) -> bool {
    bulk_target(target) || spec(target) == "rustup"
}

impl Provider for RustupProvider {
    fn name(&self) -> &'static str { "rustup" }

    fn is_available<'a>(&'a self, _: &'a ProviderContext) -> BoxFuture<'a, bool> {
        Box::pin(async { rust_program("rustup").is_some() })
    }

    fn installed<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Option<Installed>>> {
        Box::pin(async move {
            let Some(rustup) = rust_program("rustup") else { return Ok(None) };
            let toolchains = rustup_toolchains(ctx).await?;
            if rustup_bulk(target) {
                return Ok(Some(bulk_installed(self.name(), toolchains.len(), "toolchain", "toolchains", Some(rustup))));
            }
            let name = spec(target);
            if !toolchains.iter().any(|installed| installed == name) { return Ok(None) }
            let (path, version) = rustup_toolchain_info(ctx, name).await?;
            Ok(Some(Installed { version, path, channel: self.name().into(), ..Installed::default() }))
        })
    }

    fn install<'a>(&'a self, _ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(async move {
            let Some(rustup) = rust_program("rustup") else { return Ok(unavailable(target, "install", self.name())) };
            let name = spec(target);
            if rustup_bulk(target) || !plain_name(name) {
                return Ok(empty_action(target, "install", "Specify a Rust toolchain to install.", Some("skipped")));
            }
            Ok(step_action(target, "install", self.name(), &rustup, vec!["toolchain".into(), "install".into(), name.into()]))
        })
    }

    fn update<'a>(&'a self, _ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(async move {
            let Some(rustup) = rust_program("rustup") else { return Ok(unavailable(target, "update", self.name())) };
            let mut args = vec!["update".into()];
            if !rustup_bulk(target) {
                let name = spec(target);
                if !plain_name(name) {
                    return Ok(empty_action(target, "update", "Expected a Rust toolchain name.", Some("skipped")));
                }
                args.push(name.into());
            }
            if !Paths::home_dir().is_ok_and(|home| path_within(&rustup, &home)) {
                args.push("--no-self-update".into());
            }
            let mut action = step_action(target, "update", self.name(), &rustup, args);
            action.lane = ExecutionLane::Infra;
            Ok(action)
        })
    }
}

pub(super) fn path_within(path: &Path, root: &Path) -> bool {
    if cfg!(windows) {
        let path = path.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
        let root = root.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
        path == root || path.strip_prefix(root.trim_end_matches('/')).is_some_and(|rest| rest.starts_with('/'))
    } else {
        path.starts_with(root)
    }
}

struct GoProvider;

const GO_MAGIC: &[u8] = b"\xff Go buildinf:";
const GO_MODULE_START: &[u8] = b"\x30\x77\xaf\x0c\x92\x74\x08\x02\x41\xe1\xc1\x07\xe6\xd6\x18\xe6";
const GO_MODULE_END: &[u8] = b"\xf9\x32\x43\x31\x86\x18\x20\x72\x00\x82\x42\x10\x41\x16\xd8\xf2";
const GO_SCAN_LIMIT: u64 = 256 * 1024 * 1024;
const GO_INFO_LIMIT: u64 = 4 * 1024 * 1024;

#[derive(Clone)]
struct GoBinary {
    path: PathBuf,
    package: String,
    module: String,
    version: String,
}

impl GoBinary {
    fn published(&self) -> bool {
        self.package != "command-line-arguments" && !self.module.is_empty() && !self.version.is_empty()
    }

    fn record(&self) -> PackageRecord {
        let mut record = package_record("go", &self.package, &self.version);
        record.path = Some(self.path.clone());
        record.commands = self.path.file_name().and_then(|name| name.to_str()).map(|name| {
            if self.path.extension().and_then(|ext| ext.to_str()).is_some_and(|ext| ext.eq_ignore_ascii_case("exe")) {
                name[..name.len() - 4].to_owned()
            } else {
                name.to_owned()
            }
        }).into_iter().collect();
        record
    }
}

fn go_config(platform: PlatformKind) -> BTreeMap<String, String> {
    if env::var("GOENV").is_ok_and(|value| value == "off") {
        return BTreeMap::new();
    }
    let path = env_path("GOENV").or_else(|| {
        let home = Paths::home_dir().ok()?;
        let base = match platform {
            PlatformKind::Windows => env_path("APPDATA").unwrap_or_else(|| home.join("AppData/Roaming")),
            PlatformKind::MacOs => home.join("Library/Application Support"),
            PlatformKind::Linux => env_path("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config")),
        };
        Some(base.join("go/env"))
    });
    path.and_then(|path| read_text(&path, 64 * 1024)).unwrap_or_default().lines()
        .filter_map(|line| line.split_once('='))
        .filter(|(key, _)| matches!(*key, "GOBIN" | "GOPATH" | "GOPROXY" | "GOPRIVATE" | "GONOPROXY"))
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect()
}

fn go_bin(config: &BTreeMap<String, String>) -> Option<PathBuf> {
    let configured_path = |key| {
        env::var_os(key).filter(|value| !value.is_empty())
            .or_else(|| config.get(key).map(std::ffi::OsString::from))
    };
    if let Some(bin) = configured_path("GOBIN").map(PathBuf::from).filter(|path| path.is_absolute()) {
        return Some(bin);
    }
    if let Some(gopath) = configured_path("GOPATH") {
        if let Some(root) = env::split_paths(&gopath).next().filter(|path| path.is_absolute()) {
            return Some(root.join("bin"));
        }
    }
    Paths::home_dir().ok().map(|home| home.join("go/bin"))
}

fn go_package(spec: &str) -> &str {
    spec.split('@').next().unwrap_or_default()
}

fn go_binary_name(package: &str) -> &str {
    let mut parts = package.rsplit('/');
    let last = parts.next().unwrap_or_default();
    if last.strip_prefix('v').is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit())) {
        parts.next().unwrap_or(last)
    } else {
        last
    }
}

fn go_module_info(path: &Path, text: &str) -> Option<GoBinary> {
    let mut package = None;
    let mut module = "";
    let mut version = "";
    for line in text.lines() {
        let mut fields = line.trim_start_matches('\t').split('\t');
        match fields.next() {
            Some("path") => package = fields.next(),
            Some("mod") => {
                module = fields.next().unwrap_or_default();
                version = fields.next().unwrap_or_default();
            }
            _ => {}
        }
    }
    let package = package.filter(|name| !name.is_empty()).unwrap_or(module);
    if package.is_empty() { return None }
    Some(GoBinary {
        path: path.to_path_buf(),
        package: package.to_owned(),
        module: module.to_owned(),
        version: if version == "(devel)" { String::new() } else { version.trim_start_matches('v').to_owned() },
    })
}

fn go_inline_string(reader: &mut impl Read) -> Option<Vec<u8>> {
    let mut length = 0u64;
    for shift in (0..=28).step_by(7) {
        let mut byte = [0];
        reader.read_exact(&mut byte).ok()?;
        length |= u64::from(byte[0] & 0x7f) << shift;
        if byte[0] & 0x80 == 0 {
            if length > GO_INFO_LIMIT { return None }
            let mut bytes = Vec::new();
            reader.take(length).read_to_end(&mut bytes).ok()?;
            return (bytes.len() as u64 == length).then_some(bytes);
        }
    }
    None
}

fn go_module_frame(path: &Path, bytes: &[u8]) -> Option<GoBinary> {
    let body = bytes.strip_prefix(GO_MODULE_START)?;
    let end = body.windows(GO_MODULE_END.len()).position(|window| window == GO_MODULE_END)?;
    go_module_info(path, std::str::from_utf8(&body[..end]).ok()?)
}

enum GoScan {
    Found(GoBinary),
    Unreadable,
    NotGo,
}

fn scan_go_binary(path: &Path, allow_missing_header: bool) -> GoScan {
    fn scan(path: &Path, allow_missing_header: bool) -> Option<GoScan> {
        let metadata = fs::metadata(path).ok()?;
        if !metadata.is_file() || metadata.len() < 32 { return Some(GoScan::NotGo) }
        let mut file = File::open(path).ok()?;
        let mut header = [0; 4];
        file.read_exact(&mut header).ok()?;
        if !matches!(&header,
            b"\x7fELF" | b"MZ\x90\x00" | b"\xcf\xfa\xed\xfe" | b"\xfe\xed\xfa\xcf"
                | b"\xce\xfa\xed\xfe" | b"\xfe\xed\xfa\xce" | b"\xca\xfe\xba\xbe"
                | b"\xbe\xba\xfe\xca" | b"\xca\xfe\xba\xbf" | b"\xbf\xba\xfe\xca")
            && !header.starts_with(b"MZ")
        {
            return Some(GoScan::NotGo);
        }
        let mut buffer = vec![0; 64 * 1024];
        buffer[..4].copy_from_slice(&header);
        let mut carry = 4usize;
        let mut file_pos = 4u64;
        let mut cursor_dirty = false;
        let mut legacy = false;
        let mut go_header = false;
        let mut packed = false;
        let mut stripped_go = false;
        let mut framed = None;
        let scan_end = metadata.len().min(GO_SCAN_LIMIT);
        while file_pos < scan_end {
            if cursor_dirty {
                file.seek(SeekFrom::Start(file_pos)).ok()?;
                cursor_dirty = false;
            }
            let to_read = (scan_end - file_pos).min((buffer.len() - carry) as u64) as usize;
            file.read_exact(&mut buffer[carry..carry + to_read]).ok()?;
            let block_start = file_pos - carry as u64;
            let len = carry + to_read;
            file_pos += to_read as u64;
            let block = &buffer[..len];
            if block_start == 0 {
                packed = block.windows(4).any(|window| window == b"UPX!");
            }
            if allow_missing_header && !stripped_go {
                stripped_go = block.windows(11).any(|window| window == b"Go build ID");
            }
            for (index, byte) in block.iter().enumerate().filter(|(_, byte)| **byte == 0xff || **byte == GO_MODULE_START[0]) {
                let at = block_start + index as u64;
                if *byte == 0xff && block[index..].starts_with(GO_MAGIC) {
                    cursor_dirty = true;
                    file.seek(SeekFrom::Start(at)).ok()?;
                    let mut header = [0; 32];
                    if file.read_exact(&mut header).is_err() { continue }
                    if header[15] & 2 != 0 {
                        let version = go_inline_string(&mut file);
                        if version.as_ref().is_some_and(|bytes| bytes.starts_with(b"go") || bytes.starts_with(b"devel ")) {
                            go_header = true;
                            if let Some(module) = go_inline_string(&mut file) {
                                if let Some(binary) = go_module_frame(path, &module) {
                                    return Some(GoScan::Found(binary));
                                }
                                if module.is_empty() {
                                    return Some(GoScan::NotGo);
                                }
                            }
                        }
                    } else if matches!(header[14], 4 | 8) && header[15] <= 1 {
                        legacy = true;
                        if let Some(binary) = framed.take() {
                            return Some(GoScan::Found(binary));
                        }
                    }
                } else if block[index..].starts_with(GO_MODULE_START) {
                    cursor_dirty = true;
                    file.seek(SeekFrom::Start(at)).ok()?;
                    let mut body = Vec::new();
                    file.by_ref().take(GO_INFO_LIMIT).read_to_end(&mut body).ok()?;
                    if let Some(binary) = go_module_frame(path, &body) {
                        if legacy {
                            return Some(GoScan::Found(binary));
                        }
                        framed = Some(binary);
                    }
                }
            }
            // Keep enough overlap for markers that straddle two reads.
            if file_pos >= scan_end { break }
            let overlap = (GO_MODULE_START.len() - 1).min(len);
            buffer.copy_within(len - overlap..len, 0);
            carry = overlap;
        }
        if let Some(binary) = framed {
            return Some(GoScan::Found(binary));
        }
        Some(if legacy || packed || go_header || stripped_go { GoScan::Unreadable } else { GoScan::NotGo })
    }

    scan(path, allow_missing_header).unwrap_or(GoScan::NotGo)
}

async fn go_read_binary(path: &Path, targeted: bool) -> Option<GoBinary> {
    let owned = path.to_path_buf();
    match tokio::task::spawn_blocking(move || scan_go_binary(&owned, targeted)).await.ok()? {
        GoScan::Found(binary) => Some(binary),
        GoScan::NotGo => None,
        GoScan::Unreadable => {
            let go = platform::which("go")?;
            let output = read_in_home(&go, &["version", "-m", path.to_str()?], READ_TIMEOUT,
                vec![("GOTOOLCHAIN".into(), "local".into())]).await?;
            go_module_info(path, &output)
        }
    }
}

async fn go_binaries(ctx: &ProviderContext) -> Result<Arc<Vec<GoBinary>>> {
    ctx.memo.get_or_try_init("provider:go:binaries", || async {
        let Some(root) = go_bin(&go_config(ctx.platform)) else { return Ok(Vec::new()) };
        let mut paths = Vec::new();
        for entry in fs::read_dir(root).into_iter().flatten().flatten() {
            let path = entry.path();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if !entry.metadata().is_ok_and(|metadata| metadata.permissions().mode() & 0o111 != 0) {
                    continue;
                }
            }
            if ctx.platform == PlatformKind::Windows
                && !path.extension().and_then(|ext| ext.to_str()).is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
            {
                continue;
            }
            paths.push(path);
        }
        let permits = Arc::new(tokio::sync::Semaphore::new(4));
        let mut tasks = tokio::task::JoinSet::new();
        for path in paths {
            let permits = Arc::clone(&permits);
            tasks.spawn(async move {
                let Ok(_permit) = permits.acquire_owned().await else {
                    return None;
                };
                go_read_binary(&path, false).await
            });
        }
        let mut binaries = Vec::new();
        while let Some(joined) = tasks.join_next().await {
            if let Ok(Some(binary)) = joined {
                binaries.push(binary);
            }
        }
        binaries.sort_unstable_by(|a, b| a.package.cmp(&b.package).then_with(|| a.path.cmp(&b.path)));
        Ok(binaries)
    }).await
}

async fn go_target_binary(ctx: &ProviderContext, target: &Target) -> Result<Option<GoBinary>> {
    let package = go_package(spec(target));
    let binaries = go_binaries(ctx).await?;
    if let Some(binary) = binaries.iter().find(|binary| binary.package == package) {
        return Ok(Some(binary.clone()));
    }
    let Some(root) = go_bin(&go_config(ctx.platform)) else { return Ok(None) };
    for command in target.commands.iter().map(String::as_str).chain([go_binary_name(package)]) {
        if !plain_name(command) { continue }
        if let Some(path) = executable_in(&root, command) {
            if let Some(binary) = go_read_binary(&path, true).await {
                if binary.module == package || binary.package == package {
                    return Ok(Some(binary));
                }
            }
        }
    }
    Ok(None)
}

fn go_public_request_allowed(ctx: &ProviderContext) -> bool {
    // NetClient honors the active environment. Keep persisted private/proxy
    // settings from falling through to the public proxy when no environment value overrides them.
    let config = go_config(ctx.platform);
    ["GOPRIVATE", "GONOPROXY", "GOPROXY"].into_iter().all(|key| {
        env::var(key).is_ok_and(|value| !value.trim().is_empty())
            || config.get(key).is_none_or(|value| {
                value.trim().is_empty()
                    || (key == "GOPROXY" && value.split([',', '|']).next().is_some_and(|first| first.trim() == "https://proxy.golang.org"))
            })
    })
}

fn valid_go_package(package: &str) -> bool {
    !package.is_empty() && package.split('/').all(|part| {
        !matches!(part, "" | "." | "..") && !part.starts_with('-')
            && part.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~'))
    })
}

impl GoProvider {
    async fn change(&self, ctx: &ProviderContext, target: &Target, kind: &str) -> Result<Action> {
        let Some(go) = platform::which("go") else { return Ok(unavailable(target, kind, self.name())) };
        let package = go_package(spec(target));
        if !valid_go_package(package) {
            return Ok(empty_action(target, kind, "Expected a Go module or command package path.", Some("skipped")));
        }
        if kind == "update" && go_target_binary(ctx, target).await?.is_some_and(|binary| !binary.published()) {
            return Ok(empty_action(target, kind, "This Go command was built locally.", Some("skipped")));
        }
        let mut action = step_action(target, kind, self.name(), &go, vec!["install".into(), format!("{package}@latest")]);
        if let Some(step) = action.steps.first_mut() {
            step.cwd = Paths::home_dir().ok();
        }
        Ok(action)
    }
}

async fn go_proxy_latest_memo(ctx: &ProviderContext, module: &str) -> Result<Option<String>> {
    let key = format!("go:proxy_latest:{module}");
    Ok(ctx
        .memo
        .get_or_try_init(&key, || async { ctx.net.go_proxy_latest(module).await })
        .await?
        .as_ref()
        .clone())
}

impl Provider for GoProvider {
    fn name(&self) -> &'static str { "go" }

    fn is_available<'a>(&'a self, _: &'a ProviderContext) -> BoxFuture<'a, bool> {
        Box::pin(async { platform::which("go").is_some() })
    }

    fn installed<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Option<Installed>>> {
        Box::pin(async move { Ok(go_target_binary(ctx, target).await?.as_ref().map(|binary| as_installed(&binary.record()))) })
    }

    fn latest<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Option<Latest>>> {
        Box::pin(async move {
            if !go_public_request_allowed(ctx) { return Ok(None) }
            if let Some(binary) = go_target_binary(ctx, target).await? {
                if binary.published() && valid_go_package(&binary.module) {
                    return Ok(checked_latest(go_proxy_latest_memo(ctx, &binary.module).await?, "Go module proxy"));
                }
                return Ok(None);
            }
            let mut package = go_package(spec(target));
            for _ in 0..4 {
                if !valid_go_package(package) || !package.contains('/') { break }
                if let Some(version) = go_proxy_latest_memo(ctx, package).await? {
                    return Ok(checked_latest(Some(version), "Go module proxy"));
                }
                let Some((parent, _)) = package.rsplit_once('/') else { break };
                package = parent;
            }
            Ok(None)
        })
    }

    fn extras<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, Result<Vec<PackageRecord>>> {
        Box::pin(async move { Ok(go_binaries(ctx).await?.iter().filter(|binary| binary.published()).map(GoBinary::record).collect()) })
    }

    fn prefetch<'a>(&'a self, ctx: &'a ProviderContext, targets: &'a [Target]) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if !targets.is_empty() {
                go_binaries(ctx).await?;
            }
            Ok(())
        })
    }

    fn install<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(self.change(ctx, target, "install"))
    }

    fn update<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(self.change(ctx, target, "update"))
    }
}

struct MiseProvider;

#[derive(Clone)]
struct MiseTool {
    record: PackageRecord,
    requested: String,
}

#[derive(Clone)]
struct MiseOutdated {
    installed_version: String,
    latest: String,
    requested: String,
    upgradable: bool,
}

fn mise_name(name: &str) -> bool {
    name.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':' | b'/' | b'@'))
}

async fn mise_tools(ctx: &ProviderContext) -> Result<Arc<BTreeMap<String, MiseTool>>> {
    ctx.memo.get_or_try_init("provider:mise:tools", || async {
        let Some(mise) = platform::which("mise") else { return Ok(BTreeMap::new()) };
        let Some(text) = read_in_home(&mise, &["ls", "--global", "--json"], READ_TIMEOUT, Vec::new()).await else {
            return Ok(BTreeMap::new());
        };
        let Ok(data) = serde_json::from_str::<Value>(&text) else { return Ok(BTreeMap::new()) };
        let Some(tools) = data.as_object() else { return Ok(BTreeMap::new()) };
        Ok(tools.iter().filter_map(|(name, rows)| {
            if !mise_name(name) { return None }
            let rows = rows.as_array()?;
            let mut pinned = rows.iter().filter(|row| {
                row.get("source").is_some_and(|source| !source.is_null())
                    && row.get("installed").and_then(Value::as_bool).unwrap_or(true)
            });
            let first = pinned.next()?;
            let row = if first.get("active").and_then(Value::as_bool) == Some(true) {
                first
            } else {
                pinned.find(|row| row.get("active").and_then(Value::as_bool) == Some(true)).unwrap_or(first)
            };
            let text = |key| row.get(key).and_then(Value::as_str).unwrap_or_default();
            let mut record = package_record("mise", name, text("version"));
            record.path = Some(PathBuf::from(text("install_path"))).filter(|path| path.is_absolute());
            Some((name.clone(), MiseTool { record, requested: text("requested_version").to_owned() }))
        }).collect())
    }).await
}

fn mise_within_pin(requested: &str, latest: &str, bump: Option<&Value>) -> bool {
    if bump.is_some_and(|marker| marker.as_bool() == Some(true)
        || marker.as_str().is_some_and(|bump| !bump.trim().is_empty())) {
        return false;
    }
    let requested = requested.trim();
    let prefix = requested.strip_prefix("prefix:").unwrap_or(requested).trim().to_ascii_lowercase();
    if matches!(prefix.as_str(), "" | "latest" | "lts" | "stable" | "current" | "nightly" | "canary" | "beta" | "rc" | "system") {
        return true;
    }
    let latest = latest.trim().to_ascii_lowercase();
    let number = prefix.strip_prefix('v').unwrap_or(&prefix);
    let latest_number = latest.strip_prefix('v').unwrap_or(&latest);
    let takes_prefix = |prefix: &str, value: &str| {
        value == prefix || value.strip_prefix(prefix).is_some_and(|rest| rest.starts_with(['.', '-', '+']))
    };
    let numeric = |text: &str| {
        text.split('.').all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
    };
    let number_prefix = number.strip_suffix(".x").or_else(|| number.strip_suffix(".*")).unwrap_or(number);
    if numeric(number_prefix) {
        return takes_prefix(number_prefix, latest_number);
    }
    if let Some((base, _)) = number.split_once(['-', '+']) {
        if numeric(base) {
            return latest_number == number;
        }
    }
    if let Some((name, version)) = prefix.split_once('-') {
        if name.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) && numeric(version) {
            return takes_prefix(&prefix, &latest);
        }
    }
    // For arbitrary ranges, use mise's bump marker as the authoritative signal.
    true
}

async fn mise_outdated(ctx: &ProviderContext) -> Result<Arc<Option<BTreeMap<String, MiseOutdated>>>> {
    ctx.memo.get_or_try_init("provider:mise:outdated", || async {
        let Some(mise) = platform::which("mise") else { return Ok(None) };
        let Some(text) = read_in_home(&mise, &["outdated", "--json"], 60, Vec::new()).await else {
            return Ok(None);
        };
        let Ok(data) = serde_json::from_str::<Value>(&text) else { return Ok(None) };
        let rows: Vec<(&str, &Value)> = match &data {
            Value::Object(rows) => rows.iter().map(|(name, row)| (name.as_str(), row)).collect(),
            Value::Array(rows) => rows.iter().map(|row| ("", row)).collect(),
            _ => return Ok(None),
        };
        let tools = mise_tools(ctx).await?;
        let mut found = BTreeMap::new();
        for (fallback, row) in rows {
            let field = |key| row.get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
            let name = field("name").unwrap_or(fallback);
            let (Some(tool), Some(latest)) = (tools.get(name), field("latest")) else { continue };
            let requested = field("requested").unwrap_or(&tool.requested);
            let current = field("current").unwrap_or(&tool.record.version);
            if current == latest { continue }
            found.insert(name.to_owned(), MiseOutdated {
                installed_version: current.to_owned(),
                latest: latest.to_owned(),
                requested: requested.to_owned(),
                upgradable: mise_within_pin(requested, latest, row.get("bump")),
            });
        }
        Ok(Some(found))
    }).await
}

impl Provider for MiseProvider {
    fn name(&self) -> &'static str { "mise" }

    fn is_available<'a>(&'a self, _: &'a ProviderContext) -> BoxFuture<'a, bool> {
        Box::pin(async { platform::which("mise").is_some() })
    }

    fn installed<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Option<Installed>>> {
        Box::pin(async move {
            let tools = mise_tools(ctx).await?;
            if bulk_target(target) {
                return Ok((!tools.is_empty()).then(|| bulk_installed(self.name(), tools.len(), "tool", "tools", None)));
            }
            Ok(tools.get(spec(target)).map(|tool| {
                let mut installed = as_installed(&tool.record);
                if !tool.requested.is_empty() {
                    installed.detail = format!("Requested {}", tool.requested);
                }
                installed
            }))
        })
    }

    fn latest<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Option<Latest>>> {
        Box::pin(async move {
            if bulk_target(target) { return Ok(None) }
            let details = mise_outdated(ctx).await?;
            let Some(details) = details.as_ref() else { return Ok(None) };
            if let Some(info) = details.get(spec(target)) {
                let version = if info.upgradable { &info.latest } else { &info.installed_version };
                return Ok(checked_latest(Some(version.clone()), self.name()));
            }
            Ok(checked_latest(mise_tools(ctx).await?.get(spec(target)).map(|tool| tool.record.version.clone()), self.name()))
        })
    }

    fn outdated<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, Result<HashMap<String, String>>> {
        Box::pin(async move {
            Ok(mise_outdated(ctx).await?.as_ref().iter().flat_map(|rows| rows.iter())
                .filter(|(_, info)| info.upgradable).map(|(name, info)| (name.clone(), info.latest.clone())).collect())
        })
    }

    fn extras<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, Result<Vec<PackageRecord>>> {
        Box::pin(async move { Ok(mise_tools(ctx).await?.values().map(|tool| tool.record.clone()).collect()) })
    }

    fn update<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(async move {
            let Some(mise) = platform::which("mise") else { return Ok(unavailable(target, "update", self.name())) };
            let home = Paths::home_dir()?;
            let mut args = vec!["-C".into(), home.to_string_lossy().into_owned(), "upgrade".into()];
            let mut note = String::new();
            let tools = mise_tools(ctx).await?;
            let details = mise_outdated(ctx).await?;
            let details = details.as_ref().as_ref();
            if bulk_target(target) {
                let mut held = Vec::new();
                for name in tools.keys() {
                    match details.and_then(|details| details.get(name)) {
                        Some(info) if !info.upgradable => held.push(name.as_str()),
                        Some(_) => args.push(name.clone()),
                        None if details.is_none() => args.push(name.clone()),
                        None => {}
                    }
                }
                if !held.is_empty() {
                    note = format!("Held back by mise config pins: {}.", held.join(", "));
                }
                if args.len() == 3 {
                    if note.is_empty() {
                        note = if tools.is_empty() { "Your global mise config pins no tools." } else { "All mise tools are current within their config pins." }.into();
                    }
                    return Ok(empty_action(target, "update", note, Some("skipped")));
                }
            } else {
                let name = spec(target);
                if !tools.contains_key(name) {
                    return Ok(empty_action(target, "update", "The global mise config does not list this installed tool.", Some("skipped")));
                }
                if let Some(info) = details.and_then(|details| details.get(name)).filter(|info| !info.upgradable) {
                    return Ok(empty_action(target, "update",
                        format!("Pinned to {} in your mise config ({} available).", info.requested, info.latest),
                        Some("skipped")));
                }
                args.push(name.to_owned());
            }
            let mut action = step_action(target, "update", self.name(), &mise, args);
            action.lane = ExecutionLane::Infra;
            if let Some(step) = action.steps.first_mut() {
                step.cwd = Some(home);
                action.note = note;
            }
            Ok(action)
        })
    }
}

struct VscodeExtProvider;

const EDITORS: &[(&str, &str, &str)] = &[
    ("VS Code", "code", "Code"),
    ("VS Code Insiders", "code-insiders", "Code - Insiders"),
    ("Cursor", "cursor", "Cursor"),
    ("Windsurf", "windsurf", "Windsurf"),
    ("VSCodium", "codium", "VSCodium"),
];

struct Editor {
    label: &'static str,
    program: Option<PathBuf>,
    disabled: bool,
    supported: bool,
    extensions: Vec<PackageRecord>,
}

fn editor_settings(ctx: &ProviderContext, data_name: &str) -> Option<PathBuf> {
    let home = Paths::home_dir().ok()?;
    let base = match ctx.platform {
        PlatformKind::MacOs => home.join("Library/Application Support"),
        PlatformKind::Linux => env_path("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config")),
        PlatformKind::Windows => env_path("APPDATA").unwrap_or_else(|| home.join("AppData/Roaming")),
    };
    Some(base.join(data_name).join("User/settings.json"))
}

fn extensions_disabled(settings: &Path) -> bool {
    let Some(text) = read_text(settings, 4 * 1024 * 1024) else { return false };
    // Leave quoted text intact when stripping JSONC comments and trailing commas.
    static COMMENTS_RE: OnceLock<regex_lite::Regex> = OnceLock::new();
    static COMMAS_RE: OnceLock<regex_lite::Regex> = OnceLock::new();
    let comments = COMMENTS_RE.get_or_init(|| {
        regex_lite::Regex::new(r#"(?s)"(?:\\.|[^"\\])*"|//[^\r\n]*|/\*.*?\*/"#)
            .expect("valid JSONC comment pattern")
    });
    let strings_and_commas = COMMAS_RE.get_or_init(|| {
        regex_lite::Regex::new(r#""(?:\\.|[^"\\])*"|(,)(\s*[}\]])"#)
            .expect("valid JSONC comma pattern")
    });
    let uncommented = comments.replace_all(text.trim_start_matches('\u{feff}'), |cap: &regex_lite::Captures<'_>| {
        if cap[0].starts_with('"') { cap[0].to_owned() } else { String::new() }
    });
    let json = strings_and_commas.replace_all(&uncommented, |cap: &regex_lite::Captures<'_>| {
        cap.get(2).map_or_else(|| cap[0].to_owned(), |tail| tail.as_str().to_owned())
    });
    serde_json::from_str::<Value>(&json).ok()
        .and_then(|settings| settings.get("extensions.autoUpdate").and_then(Value::as_bool)) == Some(false)
}

async fn editor_supports_update(ctx: &ProviderContext, program: &Path) -> bool {
    let Some(program_str) = program.to_str() else { return false };
    let key = format!("vscode-ext:supports:{program_str}");
    ctx.memo.get_or_try_init(&key, || async {
        Ok(run_read(program_str, &["--help"], 15, 256 * 1024).await.ok()
            .is_some_and(|output| output.stdout.contains("--update-extensions") || output.stderr.contains("--update-extensions")))
    }).await.is_ok_and(|supported| *supported)
}

async fn editors(ctx: &ProviderContext) -> Result<Arc<Vec<Editor>>> {
    ctx.memo.get_or_try_init("provider:vscode-ext:editors", || async {
        let mut tasks = tokio::task::JoinSet::new();
        for (index, &(label, command, data_name)) in EDITORS.iter().enumerate() {
            let ctx = ctx.clone();
            tasks.spawn(async move {
                let program = platform::which(command);
                let disabled = editor_settings(&ctx, data_name)
                    .is_some_and(|settings| extensions_disabled(&settings));
                let mut supported = false;
                let mut extensions = Vec::new();
                if let Some(program_path) = program.as_deref() {
                    let (is_supported, listed) = tokio::join!(
                        async {
                            if disabled {
                                false
                            } else {
                                editor_supports_update(&ctx, program_path).await
                            }
                        },
                        read_cli(program_path, &["--list-extensions", "--show-versions"], READ_TIMEOUT),
                    );
                    supported = is_supported;
                    if let Some(text) = listed {
                        extensions = text.lines().filter_map(|line| {
                            let (name, version) = line.trim().rsplit_once('@')?;
                            if !name.contains('.') || !plain_name(name) || version.is_empty() {
                                return None;
                            }
                            let mut record = package_record("vscode-ext", name, version);
                            record.path = Some(program_path.to_path_buf());
                            record.description = label.to_owned();
                            Some(record)
                        }).collect();
                    }
                }
                (index, Editor { label, program, disabled, supported, extensions })
            });
        }
        let mut indexed = Vec::with_capacity(EDITORS.len());
        while let Some(joined) = tasks.join_next().await {
            if let Ok(item) = joined {
                indexed.push(item);
            }
        }
        indexed.sort_unstable_by_key(|(index, _)| *index);
        Ok(indexed.into_iter().map(|(_, editor)| editor).collect())
    }).await
}

impl Provider for VscodeExtProvider {
    fn name(&self) -> &'static str { "vscode-ext" }

    fn is_available<'a>(&'a self, _: &'a ProviderContext) -> BoxFuture<'a, bool> {
        Box::pin(async { EDITORS.iter().any(|&(_, command, _)| platform::which(command).is_some()) })
    }

    fn installed<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Option<Installed>>> {
        Box::pin(async move {
            let editors = editors(ctx).await?;
            if bulk_target(target) {
                let mut eligible = editors.iter().filter(|editor| editor.supported && !editor.disabled).peekable();
                let first = eligible.peek().and_then(|editor| editor.program.clone())
                    .or_else(|| editors.iter().find_map(|editor| editor.program.clone()));
                let Some(path) = first else { return Ok(None) };
                let count = if eligible.peek().is_some() {
                    eligible.map(|editor| editor.extensions.len()).sum()
                } else {
                    editors.iter().map(|editor| editor.extensions.len()).sum()
                };
                return Ok(Some(bulk_installed(self.name(), count, "extension", "extensions", Some(path))));
            }
            Ok(editors.iter().flat_map(|editor| &editor.extensions)
                .find(|extension| extension.name.eq_ignore_ascii_case(spec(target))).map(as_installed))
        })
    }

    fn update<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(async move {
            if !bulk_target(target) {
                return Ok(empty_action(target, "update", "Use the editor to update one extension.", Some("skipped")));
            }
            let editors = editors(ctx).await?;
            let mut action = empty_action(target, "update", "", None);
            action.lane = ExecutionLane::User("editor".into());
            let mut skipped = Vec::new();
            for editor in editors.iter() {
                let Some(program) = &editor.program else { continue };
                if editor.disabled {
                    skipped.push(format!("{} has extension updates turned off", editor.label));
                } else if !editor.supported {
                    skipped.push(format!("{} does not support --update-extensions", editor.label));
                } else {
                    let mut step = super::make_step(
                        program.to_string_lossy().into_owned(), vec!["--update-extensions".into()],
                        crate::model::Privilege::None, 15 * 60, format!("Update {} extensions", editor.label),
                    );
                    step.cwd = Paths::home_dir().ok();
                    action.steps.push(step);
                }
            }
            if !skipped.is_empty() {
                action.note = format!("Skipped {}.", skipped.join(", "));
            }
            if action.steps.is_empty() {
                action.result = "skipped".into();
            }
            Ok(action)
        })
    }
}
