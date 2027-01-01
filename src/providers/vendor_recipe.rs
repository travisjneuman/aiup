//! Official self-updaters, reviewed installer sources, and approved local recipes.

use std::collections::HashSet;
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use reqwest::Url;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{
    BoxFuture, Provider, ProviderContext, empty_action, is_transport_last, make_step,
    probe_command_version, single_step_action,
};
use super::cua_driver;
use super::win_system::powershell_env;
use super::lang_dev::{path_within, pypi_latest_memo, uv_bin_dir, uv_tools_root};
use super::lang_js::{
    STEP_TIMEOUT_SECS, checked_latest, env_path, executable_in, npm_latest, pnpm_home, read_json,
    read_text, spec, step_action,
};
use crate::catalog::{self, Catalog, recipes::{self, RecipeEntry, RecipeStatus}};
use crate::engine::prefs::load_preferences;
use crate::error::{AiupError, Result};
use crate::model::{Action, ExecutionLane, Installed, Latest, PlatformKind, Privilege, Step, Target};
use crate::net::parse_github_owner_repo;
use crate::paths::Paths;
use crate::platform::{self, proc::{RunOptions, run_command, run_read}};
use crate::versions::{extract_semver_like, version_cmp};

pub fn providers() -> Vec<Arc<dyn Provider>> {
    vec![Arc::new(VendorProvider), Arc::new(ScriptProvider), Arc::new(RecipeProvider)]
}

const INSTALLER_MAX_BYTES: usize = 4 * 1024 * 1024;
const COMMAND_READ_TIMEOUT: u64 = 10;
const UPDATER_IDLE_TIMEOUT: u64 = 20 * 60;
const OWN_UPDATER_TIMEOUT: u64 = 2 * 60 * 60;

fn embedded_catalog() -> Result<Arc<Catalog>> {
    static EMBEDDED: OnceLock<std::result::Result<Arc<Catalog>, String>> = OnceLock::new();
    match EMBEDDED.get_or_init(|| {
        catalog::load_embedded()
            .map(Arc::new)
            .map_err(|err| err.to_string())
    }) {
        Ok(catalog) => Ok(Arc::clone(catalog)),
        Err(msg) => Err(AiupError::Catalog(msg.clone())),
    }
}

async fn provider_catalog(ctx: &ProviderContext) -> Result<Arc<Catalog>> {
    if ctx.config.catalog_dir.is_none() {
        return embedded_catalog();
    }
    ctx.memo
        .get_or_try_init("static:vendor:catalog", || async {
            catalog::load(&ctx.config)
        })
        .await
}

fn entry_id(target: &Target) -> &str {
    target.id.rsplit(':').next().unwrap_or(&target.id)
}

fn updater_for(command: &str) -> Option<&'static [&'static str]> {
    match command {
        "claude" | "grok" | "hermes" | "goose" | "amp" | "droid" | "agent" | "cursor-agent" => Some(&["update"]),
        "opencode" | "bun" | "deno" => Some(&["upgrade"]),
        "tailscale" => Some(&["update", "--yes"]),
        "uv" => Some(&["self", "update"]),
        "pnpm" => Some(&["self-update"]),
        "brew" => Some(&["update"]),
        "yt-dlp" => Some(&["-U"]),
        _ => None,
    }
}

fn commands_for_installer(url: &str) -> &'static [&'static str] {
    for (prefix, commands) in [
        ("https://claude.ai/install.", &["claude"][..]),
        ("https://cursor.com/install", &["agent", "cursor-agent"][..]),
        ("https://antigravity.google/cli/install", &["agy"][..]),
        ("https://x.ai/cli/install", &["grok"][..]),
        ("https://aider.chat/install", &["aider"][..]),
        ("https://ampcode.com/install", &["amp"][..]),
        ("https://app.factory.ai/cli", &["droid"][..]),
        ("https://opencode.ai/", &["opencode"][..]),
        ("https://hermes-agent.nousresearch.com/install", &["hermes"][..]),
        ("https://code.kimi.com/kimi-code/install", &["kimi"][..]),
        ("https://code.kimi.com/install", &["kimi"][..]),
        ("https://astral.sh/uv/install", &["uv"][..]),
        ("https://deno.land/install", &["deno"][..]),
        ("https://bun.sh/install", &["bun"][..]),
        ("https://get.pnpm.io/install", &["pnpm"][..]),
        ("https://github.com/aaif-goose/goose/", &["goose"][..]),
        ("https://raw.githubusercontent.com/aaif-goose/goose/", &["goose"][..]),
        ("https://raw.githubusercontent.com/Homebrew/install/", &["brew"][..]),
        ("https://app.warp.dev/download/agent-cli", &["warp"][..]),
        ("https://cua.ai/driver/install.", &["cua-driver"][..]),
        ("https://raw.githubusercontent.com/lymvista/DeskDive/", &["deskdive"][..]),
    ] {
        if url.starts_with(prefix) {
            return commands;
        }
    }
    &[]
}

fn is_command(name: &str) -> bool {
    name.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+'))
}

fn explicit_updater(target: &Target) -> Option<(&str, Vec<String>)> {
    if target.channel != "vendor" {
        return None;
    }
    let spec = spec(target);
    let mut words = spec.strip_prefix("vendor:").unwrap_or(spec).split_ascii_whitespace();
    let name = words.next()?;
    let args: Vec<String> = words.map(str::to_owned).collect();
    if !is_command(name) || args.is_empty() || !args.iter().all(|word| {
        word.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'@' | b':' | b'=' | b'+' | b',' | b'~' | b'-'))
    }) {
        return None;
    }
    Some((name, args))
}

fn known_commands(target: &Target, catalog: &Catalog) -> Vec<String> {
    let raw_spec = spec(target);
    let installer = raw_spec.strip_prefix("script:").unwrap_or(raw_spec);
    let explicit = explicit_updater(target).map(|(name, _)| name);
    let installer_cmds = if installer.starts_with("https://") {
        commands_for_installer(installer)
    } else if target.channel == "vendor" {
        mac_installer(entry_id(target))
            .map(commands_for_installer)
            .unwrap_or(&[])
    } else {
        &[]
    };
    let catalog_commands = catalog
        .get(entry_id(target))
        .map(|entry| entry.commands.as_slice())
        .unwrap_or_default();

    let mut names = Vec::new();
    fn push(names: &mut Vec<String>, name: &str) {
        if is_command(name) && !names.iter().any(|known| known == name) {
            names.push(name.to_owned());
        }
    }
    if let Some(name) = explicit {
        push(&mut names, name);
    }
    for &name in installer_cmds {
        push(&mut names, name);
    }
    for name in target.commands.iter().chain(catalog_commands) {
        push(&mut names, name);
    }
    if names.is_empty() {
        if target.channel == "vendor" {
            push(&mut names, raw_spec);
        }
        push(&mut names, entry_id(target));
    }
    names
}

fn allows_uv(target: &Target, catalog: &Catalog, platform: PlatformKind, commands: &[String]) -> bool {
    target.channel == "script"
        && (catalog.get(entry_id(target)).is_some_and(|entry| {
            entry.targets_for(platform).iter().any(|target| target.channel == "uv")
        }) || commands.iter().any(|command| matches!(command.as_str(), "aider" | "vibe" | "ramalama" | "hf" | "dcode")))
}

fn path_same(left: &Path, right: &Path) -> bool {
    path_within(left, right) && path_within(right, left)
}

fn path_owned_by(path: &Path, root: &Path) -> bool {
    path_within(path, root) || fs::canonicalize(root).is_ok_and(|root| path_within(path, &root))
}

fn uv_receipt_re() -> &'static regex_lite::Regex {
    static RE: OnceLock<regex_lite::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex_lite::Regex::new(r#"(?m)^\s*install-path\s*=\s*("(?:\\.|[^"\\])*"|'[^'\r\n]*')"#)
            .expect("valid uv receipt pattern")
    })
}

fn normalize_receipt_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let normalized = path
            .to_string_lossy()
            .replace('\\', "/")
            .trim_end_matches('/')
            .to_ascii_lowercase();
        PathBuf::from(normalized)
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
}

async fn uv_receipt_paths(ctx: &ProviderContext) -> Result<Arc<HashSet<PathBuf>>> {
    ctx.memo
        .get_or_try_init("provider:uv:receipt_paths", || async {
            let platform = ctx.platform;
            tokio::task::spawn_blocking(move || {
                let mut paths = HashSet::new();
                let Some(root) = uv_tools_root(platform) else {
                    return paths;
                };
                let pattern = uv_receipt_re();
                for entry in fs::read_dir(root).into_iter().flatten().flatten() {
                    let Some(receipt) = read_text(&entry.path().join("uv-receipt.toml"), 256 * 1024) else {
                        continue;
                    };
                    for capture in pattern.captures_iter(&receipt) {
                        let quoted = &capture[1];
                        let path_text = if quoted.starts_with('\'') {
                            quoted.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')).map(str::to_owned)
                        } else {
                            serde_json::from_str::<String>(quoted).ok()
                        };
                        if let Some(text) = path_text {
                            paths.insert(normalize_receipt_path(Path::new(&text)));
                        }
                    }
                }
                paths
            })
            .await
            .map_err(|err| AiupError::Other(format!("Could not read uv tool receipts: {err}")))
        })
        .await
}

async fn uv_receipt_owns(ctx: &ProviderContext, path: &Path) -> bool {
    let Some(bin) = uv_bin_dir() else { return false };
    if !path_owned_by(path, &bin) {
        return false;
    }
    let Ok(paths) = uv_receipt_paths(ctx).await else {
        return false;
    };
    paths.contains(&normalize_receipt_path(path))
}

fn go_bin_dirs(platform: PlatformKind, home: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    fn add_gopath(dirs: &mut Vec<PathBuf>, value: &OsStr) {
        for root in env::split_paths(value).filter(|path| path.is_absolute()) {
            dirs.push(root.join("bin"));
        }
    }
    if let Some(bin) = env_path("GOBIN") {
        dirs.push(bin);
    }
    if let Some(gopath) = env::var_os("GOPATH") {
        if !gopath.is_empty() {
            add_gopath(&mut dirs, &gopath);
        }
    }
    if !env::var("GOENV").is_ok_and(|value| value == "off") {
        let env_file = env_path("GOENV").or_else(|| {
            let home = home?;
            let base = match platform {
                PlatformKind::Windows => {
                    env_path("APPDATA").unwrap_or_else(|| home.join("AppData/Roaming"))
                }
                PlatformKind::MacOs => home.join("Library/Application Support"),
                PlatformKind::Linux => {
                    env_path("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"))
                }
            };
            Some(base.join("go/env"))
        });
        if let Some(text) = env_file.and_then(|path| read_text(&path, 64 * 1024)) {
            for line in text.lines() {
                let Some((key, value)) = line.split_once('=') else {
                    continue;
                };
                let value = value.trim();
                if value.is_empty() {
                    continue;
                }
                if key == "GOBIN" {
                    let path = PathBuf::from(value);
                    if path.is_absolute() {
                        dirs.push(path);
                    }
                } else if key == "GOPATH" {
                    add_gopath(&mut dirs, OsStr::new(value));
                }
            }
        }
    }
    if let Some(home) = home {
        dirs.push(home.join("go/bin"));
    }
    dirs.dedup();
    dirs
}

async fn go_bin_dirs_cached(ctx: &ProviderContext) -> Arc<Vec<PathBuf>> {
    ctx.memo
        .get_or_try_init("go:bin_dirs", || async {
            let home = Paths::home_dir().ok();
            Ok(go_bin_dirs(ctx.platform, home.as_deref()))
        })
        .await
        .unwrap_or_else(|_| {
            let home = Paths::home_dir().ok();
            Arc::new(go_bin_dirs(ctx.platform, home.as_deref()))
        })
}

fn python_venv_script(path: &Path) -> bool {
    let Some(bin) = path.parent() else { return false };
    let Some(root) = bin.parent() else { return false };
    let bin_name = bin.file_name().and_then(|name| name.to_str()).unwrap_or_default();
    (bin_name.eq_ignore_ascii_case("scripts") && (root.join("python.exe").is_file() || root.join("pyvenv.cfg").is_file()))
        || (bin_name == "bin" && root.join("pyvenv.cfg").is_file())
}

async fn vendor_copy(ctx: &ProviderContext, path: &Path, allow_uv: bool) -> bool {
    if !path.is_file() || python_venv_script(path) {
        return false;
    }
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let home = Paths::home_dir().ok();
    let default_mise = home.as_ref().map(|home| {
        let base = if ctx.platform == PlatformKind::Windows {
            env_path("LOCALAPPDATA").unwrap_or_else(|| home.join("AppData/Local"))
        } else {
            env_path("XDG_DATA_HOME").unwrap_or_else(|| home.join(".local/share"))
        };
        base.join("mise")
    });
    let other_roots = [
        env_path("MISE_DATA_DIR"),
        env_path("MISE_INSTALLS_DIR"),
        env_path("ASDF_DATA_DIR"),
        default_mise,
        env_path("PIPX_HOME").map(|path| path.join("venvs")),
        env_path("PIPX_GLOBAL_HOME").map(|path| path.join("venvs")),
        env_path("RUSTUP_HOME"),
        env_path("CARGO_HOME").map(|path| path.join("bin")),
        env_path("CARGO_INSTALL_ROOT").map(|path| path.join("bin")),
        home.as_ref().map(|home| home.join(".cargo/bin")),
        env_path("BUN_INSTALL").map(|path| path.join("install/global")),
        Some(ctx.paths.npm_prefix.join("node_modules")),
        Some(ctx.paths.npm_prefix.join("lib/node_modules")),
    ];
    let go_roots = go_bin_dirs_cached(ctx).await;
    let bun_bin = env_path("BUN_INSTALL").map(|root| root.join("bin"));
    for candidate in [path, &resolved] {
        if ctx.platform != PlatformKind::Windows && [
            "/usr/bin", "/usr/sbin", "/bin", "/sbin", "/usr/lib", "/usr/libexec", "/usr/share",
            "/nix/store", "/snap", "/var/lib/snapd", "/var/lib/flatpak", "/run/current-system",
        ].iter().any(|root| path_within(candidate, Path::new(root))) {
            return false;
        }
        let normalized = candidate.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
        // Windows Bun shims can be regular executables, not links into install/global.
        if (normalized.contains("/.bun/bin/")
            || bun_bin.as_deref().is_some_and(|root| path_owned_by(candidate, root)))
            && !candidate.file_stem().is_some_and(|name| {
                name.eq_ignore_ascii_case("bun") || name.eq_ignore_ascii_case("bunx")
            })
        {
            return false;
        }
        if [
            "/flatpak/exports/", "/cellar/", "/caskroom/", "/windowsapps/", "/scoop/", "/chocolatey/",
            "/winget/", "/pipx/venvs/", "/mise/shims/", "/mise/installs/", "/.asdf/shims/",
            "/.asdf/installs/", "/lib/node_modules/", "/npm/node_modules/", "/.pnpm/",
            "/.bun/install/global/", "/.cargo/bin/", "/go/bin/", ".app/contents/",
            // Omarchy account launchers run whichever copy is next on PATH, often pacman's.
            "/omarchy/agent-accounts/bin/",
        ].iter().any(|part| normalized.contains(part))
            || (ctx.platform == PlatformKind::MacOs && normalized.contains(".app/"))
            || other_roots.iter().flatten().any(|root| path_owned_by(candidate, root))
            || go_roots.iter().any(|root| path_owned_by(candidate, root))
        {
            return false;
        }
        if !allow_uv && (normalized.contains("/uv/tools/")
            || uv_tools_root(ctx.platform).is_some_and(|root| path_owned_by(candidate, &root)))
        {
            return false;
        }
        if ctx.platform == PlatformKind::Windows {
            let npm_roaming = env_path("APPDATA").or_else(|| home.as_ref().map(|home| home.join("AppData/Roaming")))
                .map(|roaming| roaming.join("npm"));
            if [npm_roaming, env_path("npm_config_prefix"), env_path("NPM_CONFIG_PREFIX"), Some(ctx.paths.npm_prefix.clone())]
                .iter().flatten().any(|root| {
                    path_owned_by(candidate, &root.join("node_modules"))
                        || candidate.parent().is_some_and(|parent| path_same(parent, root))
                })
            {
                return false;
            }
        }
    }
    if !allow_uv && uv_receipt_owns(ctx, path).await {
        return false;
    }
    if let Some(home) = pnpm_home(ctx.platform) {
        if path_owned_by(path, &home) {
            let shim = read_text(path, 64 * 1024).unwrap_or_default().replace('\\', "/");
            if shim.contains("/.pnpm/") || (shim.contains("/global/") && shim.contains("/node_modules/")) {
                return false;
            }
        }
    }
    true
}

fn program_files_roots() -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"]
        .into_iter().filter_map(env_path).collect();
    roots.push(PathBuf::from(r"C:\Program Files"));
    roots.dedup();
    roots
}

fn vendor_dirs(ctx: &ProviderContext, command: &str) -> Vec<PathBuf> {
    let mut dirs = vec![ctx.paths.local_bin.clone()];
    if let Ok(home) = Paths::home_dir() {
        dirs.push(home.join(".local/bin"));
        dirs.push(home.join(".opencode/bin"));
        match command {
            "bun" | "bunx" => dirs.push(env_path("BUN_INSTALL").unwrap_or_else(|| home.join(".bun")).join("bin")),
            "deno" => dirs.push(env_path("DENO_INSTALL").unwrap_or_else(|| home.join(".deno")).join("bin")),
            "uv" | "uvx" => {
                if let Some(bin) = uv_bin_dir() { dirs.push(bin) }
            }
            "pnpm" | "pn" | "pnpx" | "pnx" => {
                if let Some(pnpm) = pnpm_home(ctx.platform) { dirs.extend([pnpm.join("bin"), pnpm]) }
            }
            "hermes" => {
                dirs.push(ctx.config.hermes_home.clone().unwrap_or_else(|| home.join(".hermes")).join("bin"));
            }
            "cua-driver" if ctx.platform == PlatformKind::Windows => {
                if let Some(bin) = cua_driver::windows_bin_dir() { dirs.push(bin) }
            }
            "deskdive" if ctx.platform == PlatformKind::Windows => {
                dirs.push(env_path("LOCALAPPDATA").unwrap_or_else(|| home.join("AppData/Local")).join("DeskDive/bin"));
            }
            "agy" if ctx.platform == PlatformKind::Windows => {
                dirs.push(env_path("LOCALAPPDATA").unwrap_or_else(|| home.join("AppData/Local")).join("agy/bin"));
            }
            "brew" if ctx.platform == PlatformKind::Linux => {
                dirs.extend([PathBuf::from("/home/linuxbrew/.linuxbrew/bin"), home.join(".linuxbrew/bin")]);
            }
            "brew" if ctx.platform == PlatformKind::MacOs => {
                dirs.extend([PathBuf::from("/opt/homebrew/bin"), PathBuf::from("/usr/local/bin")]);
            }
            _ => {}
        }
    }
    if let Some(path) = ctx.config.opencode_bin_dir.as_ref().filter(|_| command == "opencode") {
        dirs.push(path.clone());
    }
    dirs.dedup();
    dirs
}

async fn linux_package_owned(ctx: &ProviderContext, path: &Path) -> bool {
    if ctx.platform != PlatformKind::Linux {
        return false;
    }
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    // System trees were already checked in vendor_copy. Check ambiguous
    // package-manager installations that live beside standalone copies.
    if ![Path::new("/opt"), Path::new("/usr/local")].iter().any(|root| path_within(&resolved, root)) {
        return false;
    }
    let Some(path) = resolved.to_str() else { return false };
    let key = format!("provider:vendor:system-owner:{path}");
    ctx.memo.get_or_try_init(&key, || async {
        for (manager, flag) in [("/usr/bin/pacman", "-Qo"), ("/usr/bin/dpkg-query", "-S"), ("/usr/bin/rpm", "-qf")] {
            if Path::new(manager).is_file()
                && run_read(manager, &[flag, "--", path], 5, 16 * 1024).await.is_ok_and(|output| output.exit_code == 0)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }).await.is_ok_and(|owned| *owned)
}

async fn find_vendor(ctx: &ProviderContext, command: &str, allow_uv: bool) -> Option<PathBuf> {
    if ctx.platform == PlatformKind::Windows && command.eq_ignore_ascii_case("tailscale") {
        for root in program_files_roots() {
            let path = root.join("Tailscale/tailscale.exe");
            if vendor_copy(ctx, &path, false).await {
                return Some(path);
            }
        }
    }
    let dirs = vendor_dirs(ctx, command);
    for path in platform::which_all(command).into_iter()
        .chain(dirs.iter().filter_map(|dir| executable_in(dir, command)))
    {
        if vendor_copy(ctx, &path, allow_uv).await && !linux_package_owned(ctx, &path).await {
            return Some(path);
        }
    }
    None
}

#[derive(Clone)]
struct VendorProbe {
    path: PathBuf,
    version: String,
}

fn vendor_probe_key(channel: &str, allow_uv: bool, command: &str) -> String {
    let owner = if matches!(channel, "vendor" | "script") {
        "vendor"
    } else {
        channel
    };
    format!("provider:{owner}:installed:{allow_uv}:{command}")
}

async fn find_vendor_cached(
    ctx: &ProviderContext,
    channel: &str,
    command: &str,
    allow_uv: bool,
) -> Option<PathBuf> {
    let key = vendor_probe_key(channel, allow_uv, command);
    if let Some(cached) = ctx.memo.get::<Option<VendorProbe>>(&key).await {
        return cached.as_ref().as_ref().map(|probe| probe.path.clone());
    }
    find_vendor(ctx, command, allow_uv).await
}

async fn probe_vendor_command(
    ctx: &ProviderContext,
    channel: &str,
    command: &str,
    allow_uv: bool,
) -> Option<VendorProbe> {
    let key = vendor_probe_key(channel, allow_uv, command);
    ctx.memo
        .get_or_try_init(&key, || async {
            let probed = match find_vendor(ctx, command, allow_uv).await {
                Some(path) => {
                    let args: &[&str] = if command == "tailscale" {
                        &["version"]
                    } else {
                        &["--version"]
                    };
                    let version =
                        probe_command_version(&path.to_string_lossy(), args, COMMAND_READ_TIMEOUT)
                            .await
                            .unwrap_or_default();
                    Some(VendorProbe { path, version })
                }
                None => None,
            };
            Ok(probed)
        })
        .await
        .ok()
        .and_then(|cached| (*cached).clone())
}

async fn installed_vendor(ctx: &ProviderContext, target: &Target, channel: &str) -> Result<Option<Installed>> {
    let catalog = provider_catalog(ctx).await?;
    let names = known_commands(target, &catalog);
    let allow_uv = allows_uv(target, &catalog, ctx.platform, &names);
    for name in names {
        let Some(probe) = probe_vendor_command(ctx, channel, &name, allow_uv).await else {
            continue;
        };
        return Ok(Some(Installed {
            version: probe.version,
            path: Some(probe.path),
            channel: channel.to_owned(),
            ..Installed::default()
        }));
    }
    Ok(None)
}

fn release_repo(command: &str) -> Option<&'static str> {
    match command {
        "apm" => Some("microsoft/apm"),
        "bun" => Some("oven-sh/bun"),
        "claude-squad" | "cs" => Some("smtg-ai/claude-squad"),
        "deno" => Some("denoland/deno"),
        "goose" => Some("aaif-goose/goose"),
        "hermes" => Some("NousResearch/hermes-agent"),
        "jcode" => Some("1jehuang/jcode"),
        "just" => Some("casey/just"),
        "kimi" => Some("MoonshotAI/kimi-code"),
        "kitty" => Some("kovidgoyal/kitty"),
        "mise" => Some("jdx/mise"),
        "ollama" => Some("ollama/ollama"),
        "openshell" => Some("NVIDIA/OpenShell"),
        "pnpm" => Some("pnpm/pnpm"),
        "rtk" => Some("rtk-ai/rtk"),
        "unsloth" => Some("unslothai/unsloth"),
        "uv" => Some("astral-sh/uv"),
        "worktrunk" | "wt" => Some("max-sixty/worktrunk"),
        "yt-dlp" => Some("yt-dlp/yt-dlp"),
        "zed" => Some("zed-industries/zed"),
        "brew" => Some("Homebrew/brew"),
        _ => None,
    }
}

async fn tailscale_latest(ctx: &ProviderContext) -> Result<Option<Latest>> {
    let url = "https://pkgs.tailscale.com/stable/?mode=json";
    let data: Value = ctx
        .net
        .get_json_cached(url, ctx.net.default_timeout_secs(), INSTALLER_MAX_BYTES)
        .await?;
    let Some(obj) = data.as_object() else {
        return Ok(None);
    };
    let lookup = |key: &str| -> Option<String> {
        let raw = obj
            .get(key)
            .or_else(|| {
                obj.iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(key))
                    .map(|(_, value)| value)
            })?
            .as_str()?;
        extract_semver_like(raw)
    };
    let pick_newest = |keys: &[&str]| -> Option<String> {
        keys.iter()
            .filter_map(|key| lookup(key))
            .max_by(|left, right| version_cmp(left, right))
    };
    let version = match ctx.platform {
        PlatformKind::Windows => pick_newest(&["MSIsVersion", "ExesVersion"])
            .or_else(|| pick_newest(&["Version", "ShortVersion"])),
        PlatformKind::MacOs => {
            pick_newest(&["MacZipsVersion", "MacSysVersion", "MacOSVersion"])
                .or_else(|| pick_newest(&["Version", "TarballsVersion", "ShortVersion"]))
        }
        PlatformKind::Linux => pick_newest(&["TarballsVersion"])
            .or_else(|| pick_newest(&["Version", "ShortVersion"])),
    };
    Ok(checked_latest(version, url))
}

async fn vendor_metadata_version(ctx: &ProviderContext, url: &str, pattern: Option<&str>) -> Result<Option<Latest>> {
    let text = ctx.net.get_text_cached(url, ctx.net.default_timeout_secs(), INSTALLER_MAX_BYTES).await?;
    let version = if let Some(pattern) = pattern {
        regex_lite::Regex::new(pattern).ok().and_then(|pattern| {
            pattern.captures(&text).and_then(|captured| captured.get(1))
                .and_then(|matched| extract_semver_like(matched.as_str()))
        })
    } else {
        text.lines().find_map(extract_semver_like)
    };
    Ok(checked_latest(version, url))
}

async fn grok_latest(ctx: &ProviderContext) -> Result<Option<Latest>> {
    let channel = std::env::var("GROK_CHANNEL").ok().filter(|channel| !channel.is_empty()).or_else(|| {
        let home = Paths::home_dir().ok()?;
        let data = read_json(&home.join(".grok/settings_cache.json"), 1024 * 1024)?;
        data.get("release_channel")?.as_str().map(str::to_owned)
    }).filter(|channel| {
        !channel.is_empty() && channel.len() <= 32
            && channel.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
    }).unwrap_or_else(|| "stable".into());
    let primary = format!("https://x.ai/cli/{channel}");
    if let Ok(Some(release)) = vendor_metadata_version(ctx, &primary, None).await {
        return Ok(Some(release));
    }
    vendor_metadata_version(ctx, &format!("https://storage.googleapis.com/grok-build-public-artifacts/cli/{channel}"), None).await
}

async fn release_latest(ctx: &ProviderContext, target: &Target) -> Result<Option<Latest>> {
    let catalog = provider_catalog(ctx).await?;
    let names = known_commands(target, &catalog);
    let id = entry_id(target);
    let command = names.first().map(String::as_str).unwrap_or(id);
    let memo_key = format!("static:vendor:latest:{id}:{command}");
    let cached = ctx
        .memo
        .get_or_try_init(&memo_key, || async {
            match command {
                "claude" => {
                    let config = env_path("CLAUDE_CONFIG_DIR")
                        .or_else(|| Paths::home_dir().ok().map(|home| home.join(".claude")));
                    let stable = config
                        .and_then(|config| read_json(&config.join("settings.json"), 1024 * 1024))
                        .and_then(|settings| {
                            settings
                                .get("autoUpdatesChannel")
                                .and_then(Value::as_str)
                                .map(|channel| channel == "stable")
                        })
                        .unwrap_or(false);
                    let url = if stable {
                        "https://downloads.claude.ai/claude-code-releases/stable"
                    } else {
                        "https://downloads.claude.ai/claude-code-releases/latest"
                    };
                    vendor_metadata_version(ctx, url, None).await
                }
                "grok" => grok_latest(ctx).await,
                "amp" => {
                    vendor_metadata_version(
                        ctx,
                        "https://static.ampcode.com/cli/cli-version.txt",
                        None,
                    )
                    .await
                }
                "droid" => {
                    vendor_metadata_version(
                        ctx,
                        "https://downloads.factory.ai/factory-cli/LATEST",
                        None,
                    )
                    .await
                }
                "agent" | "cursor" | "cursor-agent" => {
                    vendor_metadata_version(
                        ctx,
                        "https://cursor.com/install",
                        Some(r"downloads\.cursor\.com/lab/([^/]+)/"),
                    )
                    .await
                }
                cua_driver::ID => Ok(checked_latest(
                    npm_latest(ctx, cua_driver::NPM_PACKAGE).await?,
                    "npm registry",
                )),
                "opencode" => Ok(checked_latest(
                    npm_latest(ctx, "@opencode/cli").await?,
                    "npm registry",
                )),
                "aider" => Ok(checked_latest(
                    pypi_latest_memo(ctx, "aider-chat").await?,
                    "PyPI",
                )),
                "tailscale" => tailscale_latest(ctx).await,
                _ => {
                    let repo = release_repo(command)
                        .or_else(|| release_repo(id))
                        .map(str::to_owned)
                        .or_else(|| {
                            catalog
                                .get(id)
                                .and_then(|entry| parse_github_owner_repo(&entry.docs))
                        });
                    let Some(repo) = repo else {
                        return Ok(None);
                    };
                    let release = ctx.net.github_latest_release(&repo).await?;
                    Ok(release.map(|release| {
                        let release_notes = (ctx.config.release_notes && !release.url.is_empty())
                            .then(|| release.url.clone());
                        Latest {
                            version: release.version,
                            source: release.url,
                            release_notes,
                            checked: true,
                        }
                    }))
                }
            }
        })
        .await?;
    Ok((*cached).clone())
}

fn powershell() -> Option<PathBuf> {
    if cfg!(windows) {
        let root = env_path("SystemRoot").or_else(|| env_path("windir")).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let path = root.join("System32/WindowsPowerShell/v1.0/powershell.exe");
        path.is_file().then_some(path)
    } else {
        None
    }
}

fn system_sh() -> Option<PathBuf> {
    [Path::new("/bin/sh"), Path::new("/usr/bin/sh")].into_iter()
        .find(|path| path.is_file()).map(Path::to_path_buf)
}

fn installer_program(platform: PlatformKind) -> Option<PathBuf> {
    if platform == PlatformKind::Windows { powershell() } else { system_sh() }
}

/// The step for a program set with `aiup settings updater`, or `None` when it can't run.
/// It may stay silent while it waits, so only the overall timeout applies.
pub(crate) fn own_updater_step(id: &str, path: &str) -> Option<Step> {
    let file = Path::new(path);
    if !file.is_absolute() || !file.is_file() {
        return None;
    }
    let is_ps1 = file.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("ps1"));
    let (program, args, env) = if is_ps1 {
        let shell = powershell()?.to_string_lossy().into_owned();
        let args = ["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File", path];
        let env = powershell_env(&shell);
        (shell, args.map(str::to_owned).to_vec(), env)
    } else {
        (path.to_owned(), Vec::new(), Default::default())
    };
    let mut step = make_step(program, args, Privilege::None, OWN_UPDATER_TIMEOUT, format!("Your updater for {id}"));
    step.env = env;
    step.reports_state = true;
    Some(step)
}

async fn absolute_paths_for_removal(ctx: &ProviderContext, command: &str, path: &Path) -> Vec<PathBuf> {
    if command == "brew" {
        return Vec::new();
    }
    let ordinary = vendor_dirs(ctx, command);
    let Some(parent) = path.parent() else { return Vec::new() };
    let Some(home) = Paths::home_dir().ok() else { return Vec::new() };
    if ctx.platform == PlatformKind::Windows && program_files_roots().iter().any(|root| path_owned_by(path, root)) {
        return Vec::new();
    }
    let dedicated_pnpm_home = matches!(command, "pnpm" | "pn" | "pnpx" | "pnx")
        && pnpm_home(ctx.platform).is_some_and(|pnpm| path_same(parent, &pnpm) || path_same(parent, &pnpm.join("bin")));
    // Check the command folder, not the symlink target, since removal unlinks that command.
    let user_folder = path_within(parent, &home) || path_same(parent, &ctx.paths.local_bin) || dedicated_pnpm_home;
    if !user_folder || !ordinary.iter().any(|dir| path_same(parent, dir)) {
        return Vec::new();
    }
    if dedicated_pnpm_home {
        let mut paths = vec![path.to_path_buf()];
        for shim in ["pnpm", "pn", "pnpx", "pnx"] {
            for suffix in if ctx.platform == PlatformKind::Windows { &["", ".exe", ".cmd", ".ps1"][..] } else { &[""][..] } {
                let candidate = parent.join(format!("{shim}{suffix}"));
                if !paths.contains(&candidate) && (candidate == path || vendor_copy(ctx, &candidate, false).await) {
                    paths.push(candidate);
                }
            }
        }
        return paths;
    }
    vec![path.to_path_buf()]
}

async fn remove_vendor(ctx: &ProviderContext, target: &Target, channel: &str) -> Result<Action> {
    if entry_id(target) == "brew" {
        return Ok(empty_action(
            target,
            "remove",
            "Homebrew is infrastructure and cannot be removed through aiup.",
            Some("skipped"),
        ));
    }
    let catalog = provider_catalog(ctx).await?;
    let names = known_commands(target, &catalog);
    let allow_uv = allows_uv(target, &catalog, ctx.platform, &names);
    let mut found = None;
    for command in &names {
        if let Some(path) = find_vendor_cached(ctx, channel, command, allow_uv).await {
            found = Some((command, path));
            break;
        }
    }
    let Some((command, path)) = found else {
        return Ok(empty_action(target, "remove", format!("{} is already removed.", entry_id(target)), Some("skipped")));
    };
    if command == "brew" {
        return Ok(empty_action(
            target,
            "remove",
            "Homebrew is infrastructure and cannot be removed through aiup.",
            Some("skipped"),
        ));
    }
    if allow_uv && !vendor_copy(ctx, &path, false).await {
        let uv = platform::which("uv").or_else(|| executable_in(&uv_bin_dir()?, "uv"));
        let package = catalog.get(entry_id(target)).and_then(|entry| {
            entry.targets_for(ctx.platform).iter().find(|target| target.channel == "uv")
                .and_then(|target| target.spec.split('[').next())
        }).or_else(|| match command.as_str() {
            "aider" => Some("aider-chat"),
            "vibe" => Some("mistral-vibe"),
            "dcode" => Some("deepagents-code"),
            "ramalama" | "hf" => Some(command.as_str()),
            _ => None,
        });
        if let (Some(uv), Some(package)) = (uv, package.filter(|name| is_command(name))) {
            return Ok(step_action(target, "remove", "uv", &uv, vec!["tool".into(), "uninstall".into(), package.to_owned()]));
        }
        return Ok(empty_action(target, "remove", "The uv package for this installer could not be identified.", Some("skipped")));
    }
    let paths = absolute_paths_for_removal(ctx, command, &path).await;
    if paths.is_empty() {
        return Ok(empty_action(target, "remove", "This command is outside the vendor's user installation folders.", Some("skipped")));
    }
    if ctx.platform == PlatformKind::Windows {
        let Some(powershell) = powershell() else {
            return Ok(empty_action(target, "remove", "Windows PowerShell is unavailable.", Some("skipped")));
        };
        // Pass the path via a per-step environment variable as literal data.
        let mut action = empty_action(target, "remove", "", None);
        action.lane = ExecutionLane::User(channel.to_owned());
        for path in paths {
            let mut step = make_step(
                powershell.to_string_lossy().into_owned(),
                vec!["-NoProfile".into(), "-NonInteractive".into(), "-Command".into(),
                     "Remove-Item -LiteralPath $env:AIUP_REMOVE_FILE -ErrorAction Stop".into()],
                Privilege::None, 30, format!("Unlink {}", path.display()),
            );
            step.env.insert("AIUP_REMOVE_FILE".into(), path.to_string_lossy().into_owned());
            action.steps.push(step);
        }
        return Ok(action);
    }
    let mut args = vec!["-f".into(), "--".into()];
    args.extend(paths.iter().map(|path| path.to_string_lossy().into_owned()));
    Ok(step_action(target, "remove", channel, Path::new("/bin/rm"), args))
}

struct VendorProvider;
struct ScriptProvider;
struct RecipeProvider;

fn mac_installer(id: &str) -> Option<&'static str> {
    match id {
        "brew" => Some("https://raw.githubusercontent.com/Homebrew/install/HEAD/install.sh"),
        "claude" => Some("https://claude.ai/install.sh"),
        "grok" => Some("https://x.ai/cli/install.sh"),
        "opencode" => Some("https://opencode.ai/v2/install"),
        "hermes" => Some("https://hermes-agent.nousresearch.com/install.sh"),
        "antigravity" | "agy" => Some("https://antigravity.google/cli/install.sh"),
        "warp" => Some("https://app.warp.dev/download/agent-cli"),
        "aider" => Some("https://aider.chat/install.sh"),
        "cursor" | "cursor-agent" => Some("https://cursor.com/install"),
        "goose" => Some("https://github.com/aaif-goose/goose/releases/download/stable/download_cli.sh"),
        "amp" => Some("https://ampcode.com/install.sh"),
        "droid" => Some("https://app.factory.ai/cli"),
        "uv" => Some("https://astral.sh/uv/install.sh"),
        "deno" => Some("https://deno.land/install.sh"),
        "bun" => Some("https://bun.sh/install"),
        "pnpm" => Some("https://get.pnpm.io/install.sh"),
        "kimi" => Some("https://code.kimi.com/kimi-code/install.sh"),
        "deskdive" => Some("https://raw.githubusercontent.com/lymvista/DeskDive/main/scripts/install.sh"),
        _ => None,
    }
}

fn installer_url<'a>(ctx: &ProviderContext, target: &'a Target, catalog: &'a Catalog) -> Option<&'a str> {
    let spec = spec(target);
    let spec = spec.strip_prefix("script:").unwrap_or(spec);
    if target.channel == "script" && spec.starts_with("https://") {
        return Some(spec);
    }
    if ctx.platform == PlatformKind::MacOs {
        return mac_installer(entry_id(target));
    }
    catalog.get(entry_id(target))?.targets_for(ctx.platform).iter()
        .find(|target| target.channel == "script").map(|target| target.spec.as_str())
}

const INSTALLER_HOSTS: &[&str] = &[
    "aider.chat", "aka.ms", "ampcode.com", "antigravity.google", "app.factory.ai",
    "app.warp.dev", "astral.sh", "bun.sh", "claude.ai", "cli.coderabbit.ai",
    "cli.devin.ai", "cli.kiro.dev", "code.kimi.com", "codewhale.net",
    "copilot.tencent.com", "cua.ai", "cursor.com", "deno.land", "dev.meta.ai", "get.pnpm.io",
    "gh.io", "github.com", "hermes-agent.nousresearch.com", "hf.co", "jcode.sh",
    "junie.jetbrains.com", "just.systems", "kilo.ai", "langch.in", "llmfit.axjns.dev",
    "mise.run", "mistral.ai", "ollama.com", "opencode.ai", "pi.dev", "qoder.com",
    "qwen-code-assets.oss-cn-hangzhou.aliyuncs.com", "ramalama.ai", "raw.githubusercontent.com",
    "static.devin.ai", "sw.kovidgoyal.net", "unsloth.ai", "x.ai", "zed.dev",
];

fn allowed_installer_url(ctx: &ProviderContext, target: &Target, raw: &str) -> Option<Url> {
    let url = Url::parse(raw).ok()?;
    let host = url.host_str()?;
    if url.scheme() != "https" || url.port().is_some() || !url.username().is_empty()
        || url.password().is_some() || url.fragment().is_some() || !INSTALLER_HOSTS.contains(&host)
        || raw.chars().any(|ch| ch.is_whitespace() || ch.is_control())
        || ((ctx.platform == PlatformKind::Windows) != url.path().to_ascii_lowercase().ends_with(".ps1"))
    {
        return None;
    }
    // Shared hosting and shortener domains serve unrelated installers as well.
    if matches!(host, "github.com" | "raw.githubusercontent.com" | "gh.io" | "aka.ms") {
        let canonical = embedded_catalog().ok()?;
        if installer_url(ctx, &Target { spec: String::new(), ..target.clone() }, &canonical) != Some(raw) {
            return None;
        }
    }
    Some(url)
}

fn is_uv_astral_installer(target: &Target, url: &Url) -> bool {
    entry_id(target) == "uv"
        && url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && url.host_str() == Some("astral.sh")
        && matches!(url.path(), "/uv/install.sh" | "/uv/install.ps1")
}

fn unattended_installer(url: &Url) -> bool {
    matches!((url.host_str().unwrap_or_default(), url.path()),
        ("astral.sh", "/uv/install.sh" | "/uv/install.ps1")
        | ("deno.land", "/install.sh" | "/install.ps1")
        | ("bun.sh", "/install" | "/install.ps1")
        | ("antigravity.google", "/cli/install.sh" | "/cli/install.ps1")
        | ("claude.ai", "/install.sh" | "/install.ps1")
        | ("opencode.ai", "/v2/install")
        | ("cua.ai", "/driver/install.sh" | "/driver/install.ps1")
        | ("raw.githubusercontent.com", "/lymvista/DeskDive/main/scripts/install.sh" | "/lymvista/DeskDive/main/scripts/install.ps1"))
        && url.query().is_none()
}

fn redirect_hosts<'a>(target: &Target, url: &'a Url) -> Vec<&'a str> {
    let host = url.host_str().unwrap_or_default();
    let mut allowed = vec![host];
    if is_uv_astral_installer(target, url) {
        allowed.push("releases.astral.sh");
        return allowed;
    }
    match host {
        "claude.ai" => allowed.push("downloads.claude.ai"),
        "deno.land" => allowed.push("deno.com"),
        "bun.sh" => allowed.push("bun.com"),
        "gh.io" => allowed.push("cli.github.com"),
        "hf.co" => allowed.push("huggingface.co"),
        "aka.ms" => {
            allowed.push("microsoft.com");
            allowed.push(".microsoft.com");
        }
        "antigravity.google" => allowed.push("dl.google.com"),
        _ => {}
    }
    allowed
}

fn installer_file_path(ctx: &ProviderContext, url: &Url) -> (PathBuf, PathBuf) {
    let extension = if ctx.platform == PlatformKind::Windows { "ps1" } else { "sh" };
    let digest = Sha256::digest(url.as_str().as_bytes());
    let folder = ctx.paths.cache_dir.join("installers");
    let file = folder.join(format!("{digest:x}.{extension}"));
    (folder, file)
}

fn prepare_installer_cache(cache: &Path, folder: &Path) -> Result<()> {
    Paths::ensure_private_dir(cache)?;
    Paths::ensure_private_dir(folder)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        for path in [cache, folder] {
            if fs::symlink_metadata(path)?.file_type().is_symlink() {
                return Err(AiupError::Other(format!("Installer cache is a symlink: {}", path.display())));
            }
            if fs::metadata(path)?.mode() & 0o022 != 0 {
                return Err(AiupError::Other(format!("Installer cache is writable by other users: {}", path.display())));
            }
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;

        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        for path in [cache, folder] {
            if fs::symlink_metadata(path)?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(AiupError::Other(format!("Installer cache is a reparse point: {}", path.display())));
            }
        }
    }
    Ok(())
}

pub(crate) async fn prepare_installer_step(
    ctx: &ProviderContext,
    target: &Target,
    step: &Step,
) -> Result<()> {
    let Some(raw) = step.installer_url.as_deref() else {
        return Ok(());
    };
    if ctx.dry_run {
        return Ok(());
    }
    let Some(url) = allowed_installer_url(ctx, target, raw) else {
        return Err(AiupError::Other(
            "The installer URL is outside the approved HTTPS sources for this platform.".into(),
        ));
    };
    if !ctx.interactive && !unattended_installer(&url) {
        return Err(AiupError::Other(format!(
            "Run aiup only {} in a terminal.",
            target.id
        )));
    }
    let (folder, file) = installer_file_path(ctx, &url);
    let expected_arg = file.to_string_lossy();
    let arg_matches = if ctx.platform == PlatformKind::Windows {
        step.args
            .windows(2)
            .any(|pair| pair[0] == "-File" && pair[1] == expected_arg.as_ref())
    } else {
        step.args.first().map(String::as_str) == Some("-c")
            && step.args.get(1).map(String::as_str) == Some(SH_INSTALLER)
            && step.args.get(2).map(String::as_str) == Some("aiup-installer")
            && step.args.get(3).map(String::as_str) == Some(expected_arg.as_ref())
    };
    if !arg_matches {
        return Err(AiupError::Other(
            "The installer step does not reference the expected cached installer file.".into(),
        ));
    }
    prepare_installer_cache(&ctx.paths.cache_dir, &folder)?;
    let allowed = redirect_hosts(target, &url);
    ctx.net
        .download_to_file(
            url.as_str(),
            &file,
            &allowed,
            ctx.net.default_timeout_secs().max(30),
            INSTALLER_MAX_BYTES,
        )
        .await?;
    Ok(())
}

// The path and installer flags are positional arguments to a fixed dispatcher.
const SH_INSTALLER: &str = r#"
IFS= read -r first < "$1" || exit 1
cr=$(printf '\r')
first=${first%"$cr"}
case "$first" in
  '#!/bin/bash'|'#!/bin/bash '*|'#!/usr/bin/bash'|'#!/usr/bin/bash '*|'#!/usr/bin/env bash'|'#!/usr/bin/env bash '*)
    exec bash -- "$@" ;;
  '#!/bin/sh'|'#!/bin/sh '*|'#!/usr/bin/sh'|'#!/usr/bin/sh '*|'#!/usr/bin/env sh'|'#!/usr/bin/env sh '*)
    exec sh -- "$@" ;;
esac
printf '%s\n' 'aiup: installer must name bash or sh on its first line' >&2
exit 1
"#;

async fn installer_action(ctx: &ProviderContext, target: &Target, kind: &str, catalog: &Catalog) -> Result<Action> {
    let Some(raw) = installer_url(ctx, target, catalog) else {
        return Ok(empty_action(target, kind, "No official installer is listed for this tool.", Some("skipped")));
    };
    let Some(url) = allowed_installer_url(ctx, target, raw) else {
        return Ok(empty_action(target, kind, "The installer URL is outside the approved HTTPS sources for this platform.", Some("skipped")));
    };
    if !ctx.interactive && !unattended_installer(&url) {
        return Ok(empty_action(target, kind, format!("Run aiup only {} in a terminal.", target.id), Some("deferred")));
    }
    let Some(program) = installer_program(ctx.platform) else {
        return Ok(empty_action(target, kind, "The installer interpreter is unavailable.", Some("skipped")));
    };
    let (_folder, file) = installer_file_path(ctx, &url);
    let mut args = if ctx.platform == PlatformKind::Windows {
        let mut args = vec!["-NoProfile".into()];
        if !ctx.interactive { args.push("-NonInteractive".into()); }
        args.extend(["-ExecutionPolicy".into(), "Bypass".into(), "-File".into()]);
        args
    } else {
        vec!["-c".into(), SH_INSTALLER.into(), "aiup-installer".into()]
    };
    args.push(file.to_string_lossy().into_owned());
    if url.host_str() == Some("hermes-agent.nousresearch.com") {
        args.push(if ctx.platform == PlatformKind::Windows { "-SkipBrowser" } else { "--skip-browser" }.into());
    }
    let cua = url.host_str() == Some(cua_driver::INSTALLER_HOST);
    if cua {
        args.extend(cua_driver::installer_args(ctx.platform).iter().map(|arg| (*arg).to_owned()));
    }
    let mut step = make_step(
        program.to_string_lossy().into_owned(), args, Privilege::None,
        STEP_TIMEOUT_SECS, format!("Run official installer for {}", entry_id(target)),
    );
    step.cwd = Some(Paths::home_dir()?);
    // The unattended allowlist prevents setup wizards from reaching this step.
    step.needs_tty = !unattended_installer(&url);
    step.installer_url = Some(raw.to_owned());
    if cua {
        step.env.extend(cua_driver::installer_env());
    }
    if !ctx.interactive {
        step.env.extend([("CI".into(), "1".into()), ("TERM".into(), "dumb".into())]);
        step.idle_timeout_secs = Some(UPDATER_IDLE_TIMEOUT);
    }
    Ok(single_step_action(target, kind, step, ExecutionLane::User(target.channel.clone())))
}

fn is_antigravity_cli(target: &Target, names: &[String]) -> bool {
    matches!(entry_id(target), "antigravity" | "agy") || names.iter().any(|name| name == "agy")
}

impl Provider for VendorProvider {
    fn name(&self) -> &'static str { "vendor" }

    fn is_available<'a>(&'a self, _: &'a ProviderContext) -> BoxFuture<'a, bool> {
        Box::pin(async { true })
    }

    fn installed<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Option<Installed>>> {
        Box::pin(installed_vendor(ctx, target, self.name()))
    }

    fn latest<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Option<Latest>>> {
        Box::pin(release_latest(ctx, target))
    }

    fn install<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(async move {
            let catalog = provider_catalog(ctx).await?;
            installer_action(ctx, target, "install", &catalog).await
        })
    }

    fn update<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(async move {
            let catalog = provider_catalog(ctx).await?;
            let names = known_commands(target, &catalog);
            let transport = is_transport_last(&target.id, spec(target)) || names.iter().any(|name| name == "tailscale");
            let transport_action = |note| {
                let mut action = empty_action(target, "update", note, Some("deferred"));
                action.lane = ExecutionLane::TransportLast;
                action
            };
            if transport && ctx.fleet_coordinator {
                return Ok(transport_action("Run the Tailscale update on the fleet coordinator after the fleet run."));
            }
            let explicit = explicit_updater(target).filter(|(command, _)| {
                updater_for(command).is_some() || catalog.get(entry_id(target)).is_some_and(|entry| {
                    entry.targets_for(ctx.platform).iter().any(|record| record.channel == "vendor" && record.spec == spec(target))
                })
            });
            if !ctx.force && is_antigravity_cli(target, &names) {
                return Ok(empty_action(
                    target,
                    "update",
                    "Antigravity CLI updates itself in the background.",
                    Some("self-updated"),
                ));
            }
            for command in &names {
                let Some(path) = find_vendor_cached(ctx, self.name(), command, false).await else { continue };
                if command == "agy" {
                    continue;
                }
                let args = match &explicit {
                    Some((expected, args)) if command == expected => args.clone(),
                    Some(_) => continue,
                    None => {
                        let Some(args) = updater_for(command) else { continue };
                        args.iter().map(|arg| (*arg).to_owned()).collect()
                    }
                };
                let machine = ctx.platform == PlatformKind::Windows && (transport || program_files_roots().iter().any(|root| path_owned_by(&path, root)));
                if machine && !platform::is_elevated() {
                    if transport {
                        return Ok(transport_action("Run the Tailscale update from an elevated Windows session."));
                    }
                    return Ok(empty_action(target, "update", "Run this updater from an elevated Windows session.", Some("deferred")));
                }
                if command == "brew" && args.first().map(String::as_str) == Some("update") {
                    ctx.memo.insert("brew:self_update_planned", true).await;
                }
                let mut action = step_action(target, "update", self.name(), &path, args);
                if transport {
                    action.lane = ExecutionLane::TransportLast;
                }
                if let Some(step) = action.steps.first_mut() {
                    if machine { step.privilege = Privilege::Elevated; }
                    if !ctx.interactive {
                        step.idle_timeout_secs = Some(if command == "hermes" { 180 } else { UPDATER_IDLE_TIMEOUT });
                        step.env.extend([("CI".into(), "1".into()), ("TERM".into(), "dumb".into())]);
                    }
                }
                return Ok(action);
            }
            if transport {
                let mut action = empty_action(target, "update", "Tailscale's standalone updater is unavailable.", Some("skipped"));
                action.lane = ExecutionLane::TransportLast;
                return Ok(action);
            }
            installer_action(ctx, target, "update", &catalog).await
        })
    }

    fn remove<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(remove_vendor(ctx, target, self.name()))
    }
}

impl Provider for ScriptProvider {
    fn name(&self) -> &'static str { "script" }

    fn is_available<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, bool> {
        Box::pin(async move { installer_program(ctx.platform).is_some() })
    }

    fn installed<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Option<Installed>>> {
        Box::pin(installed_vendor(ctx, target, self.name()))
    }

    fn latest<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Option<Latest>>> {
        Box::pin(release_latest(ctx, target))
    }

    fn install<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(async move {
            let catalog = provider_catalog(ctx).await?;
            installer_action(ctx, target, "install", &catalog).await
        })
    }

    fn update<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(async move {
            let catalog = provider_catalog(ctx).await?;
            let names = known_commands(target, &catalog);
            if !ctx.force && is_antigravity_cli(target, &names) {
                return Ok(empty_action(
                    target,
                    "update",
                    "Antigravity CLI updates itself in the background.",
                    Some("self-updated"),
                ));
            }
            installer_action(ctx, target, "update", &catalog).await
        })
    }

    fn remove<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(remove_vendor(ctx, target, self.name()))
    }
}

fn recipe_id(target: &Target) -> Option<&str> {
    recipes::recipe_id_of(&target.id).or_else(|| recipes::recipe_id_of(spec(target)))
        .or_else(|| recipes::valid_recipe_id(spec(target)).then(|| spec(target)))
}

fn load_recipes_from_disk(ctx: &ProviderContext) -> Result<Vec<RecipeEntry>> {
    let enabled = load_preferences(&ctx.paths)?.recipes != "off";
    recipes::load_recipes(&ctx.paths, ctx.platform, enabled)
}

async fn recipe_entry_cached(ctx: &ProviderContext, target: &Target) -> Result<Option<RecipeEntry>> {
    let Some(id) = recipe_id(target) else {
        return Ok(None);
    };
    let entries = ctx
        .memo
        .get_or_try_init("provider:recipe:entries", || async {
            load_recipes_from_disk(ctx)
        })
        .await?;
    Ok(entries.iter().find(|entry| entry.id == id).cloned())
}

fn recipe_entry_fresh(ctx: &ProviderContext, target: &Target) -> Result<Option<RecipeEntry>> {
    let Some(id) = recipe_id(target) else {
        return Ok(None);
    };
    // Reload from disk so an edit or withdrawn digest is seen at the next action.
    Ok(load_recipes_from_disk(ctx)?
        .into_iter()
        .find(|entry| entry.id == id))
}

fn direct_recipe_program(ctx: &ProviderContext, program: &str) -> bool {
    let path = Path::new(program);
    if !path.is_absolute() || recipes::check_program_path(program, ctx.platform).is_some() {
        return false;
    }
    if ctx.platform == PlatformKind::Windows {
        let allowed = |path: &Path| path.extension().and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe") || ext.eq_ignore_ascii_case("com"));
        return allowed(path) && fs::canonicalize(path).is_ok_and(|resolved| allowed(&resolved));
    }
    path.is_file()
}

async fn read_recipe_version(ctx: &ProviderContext, argv: &[String], pattern: &str) -> Option<String> {
    let (program, args) = argv.split_first()?;
    if !direct_recipe_program(ctx, program) { return None }
    let options = RunOptions {
        cwd: Some(Paths::home_dir().ok()?),
        timeout_secs: u64::from(recipes::READ_TIMEOUT_SECS),
        max_bytes: recipes::OUTPUT_LIMIT,
        ..RunOptions::default()
    };
    let output = run_command(program, args, &options, None).await.ok()?;
    if output.timed_out { return None }
    recipes::extract_version(&output.stdout, &output.stderr, pattern)
}

impl Provider for RecipeProvider {
    fn name(&self) -> &'static str { "recipe" }

    fn is_available<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, bool> {
        Box::pin(async move { ctx.paths.recipes_file().is_file() })
    }

    fn installed<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Option<Installed>>> {
        Box::pin(async move {
            let Some(entry) = recipe_entry_cached(ctx, target).await? else { return Ok(None) };
            let Some(recipe) = entry.recipe.filter(|recipe| Path::new(&recipe.present).exists()) else { return Ok(None) };
            let version = if entry.status == RecipeStatus::Approved {
                read_recipe_version(ctx, &recipe.version, &recipe.match_pattern).await.unwrap_or_default()
            } else {
                String::new()
            };
            Ok(Some(Installed {
                version, path: Some(PathBuf::from(recipe.present)), channel: self.name().into(),
                detail: entry.status.to_string(), ..Installed::default()
            }))
        })
    }

    fn latest<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Option<Latest>>> {
        Box::pin(async move {
            let Some(entry) = recipe_entry_cached(ctx, target).await? else { return Ok(None) };
            if entry.status != RecipeStatus::Approved { return Ok(None) }
            let Some(recipe) = entry.recipe.filter(|recipe| Path::new(&recipe.present).exists()) else { return Ok(None) };
            let (Some(argv), Some(pattern)) = (recipe.latest, recipe.latest_match) else { return Ok(None) };
            Ok(checked_latest(read_recipe_version(ctx, &argv, &pattern).await, self.name()))
        })
    }

    fn update<'a>(&'a self, ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(async move {
            let Some(entry) = recipe_entry_fresh(ctx, target)? else {
                return Ok(empty_action(target, "update", "This recipe is unavailable.", Some("deferred")));
            };
            match entry.status {
                RecipeStatus::Approved => {}
                RecipeStatus::New | RecipeStatus::Changed => {
                    return Ok(empty_action(target, "update",
                        format!("New or changed recipe: approve it with aiup recipe approve {} in a terminal.", entry.id),
                        Some("deferred")));
                }
                status => {
                    return Ok(empty_action(target, "update", format!("Recipe {} is {status}.", entry.id), Some("deferred")));
                }
            }
            let Some(recipe) = entry.recipe.filter(|recipe| Path::new(&recipe.present).exists()) else {
                return Ok(empty_action(target, "update", "The recipe's program is no longer installed.", Some("deferred")));
            };
            let Some((program, args)) = recipe.update.split_first() else {
                return Ok(empty_action(target, "update", "The recipe has no update command.", Some("deferred")));
            };
            if !direct_recipe_program(ctx, program) {
                return Ok(empty_action(target, "update", "The recipe must name a directly executable program.", Some("deferred")));
            }
            if recipe.sudo && ((ctx.no_sudo && !platform::is_root()) || ctx.platform == PlatformKind::Windows) {
                return Ok(empty_action(target, "update", "This recipe requires sudo.", Some("deferred")));
            }
            let privilege = if recipe.sudo { Privilege::Sudo } else { Privilege::None };
            let mut step = make_step(program.clone(), args.to_vec(), privilege, u64::from(recipe.timeout), recipe.label);
            step.cwd = Some(Paths::home_dir()?);
            step.needs_tty = recipe.sudo && ctx.interactive;
            let lane = if recipe.sudo { ExecutionLane::System } else { ExecutionLane::User(self.name().into()) };
            Ok(single_step_action(target, "update", step, lane))
        })
    }

    fn install<'a>(&'a self, _: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(async move {
            Ok(empty_action(target, "install", "A recipe only updates a tool that is already installed.", Some("skipped")))
        })
    }

    fn remove<'a>(&'a self, _: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(async move {
            Ok(empty_action(target, "remove", "Remove the tool through its installer.", Some("skipped")))
        })
    }
}
