//! Save local opt-outs after a managed install or update.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use crate::model::{PlatformKind, Target};
use crate::paths::Paths;
use crate::platform::proc::{RunOptions, run_command};
use crate::providers::{cua_driver, lang_js::npm_modules};
use crate::timeutil::random_hex;

use super::EngineContext;

fn brew_bin(command: &str) -> Option<PathBuf> {
    let mut prefixes = Vec::new();
    if cfg!(target_os = "macos") {
        prefixes.extend([PathBuf::from("/opt/homebrew"), PathBuf::from("/usr/local")]);
    } else if cfg!(target_os = "linux") {
        prefixes.push(PathBuf::from("/home/linuxbrew/.linuxbrew"));
        prefixes.push(Paths::home_dir().ok()?.join(".linuxbrew"));
    }
    let configured = std::env::var_os("HOMEBREW_PREFIX").filter(|s| !s.is_empty());
    let mut paths = prefixes.into_iter()
        .filter(|p| configured.as_ref().is_none_or(|prefix| p == Path::new(prefix)))
        .map(|p| p.join("bin").join(command))
        .filter(|p| p.is_file());
    let path = paths.next()?;
    // With two installations we cannot tell which one the provider changed.
    paths.next().is_none().then_some(path)
}

fn kiro_bin(channel: &str) -> Option<PathBuf> {
    match channel {
        "brew-cask" => brew_bin("kiro-cli"),
        "aur" => Some(PathBuf::from("/usr/bin/kiro-cli")),
        "scoop" => Some(crate::providers::win_system::scoop_roots().0?
            .join("apps/kiro-cli/current/kiro-cli.exe")),
        "script" => {
            let bin = Paths::home_dir().ok()?.join(".local/bin");
            let path = bin.join(if cfg!(windows) { "kiro-cli.exe" } else { "kiro-cli" });
            path.symlink_metadata().ok()?.is_file().then_some(path)
        }
        _ => None,
    }
}

fn rtk_bin(channel: &str) -> Option<PathBuf> {
    match channel {
        "brew-formula" => brew_bin("rtk"),
        "aur" => Some(PathBuf::from("/usr/bin/rtk")),
        "scoop" => crate::providers::win_system::scoop_roots()
            .0
            .map(|root| root.join("apps/rtk/current/rtk.exe")),
        "script" => Paths::home_dir().ok().and_then(|home| {
            let path = home.join(".local/bin").join(if cfg!(windows) { "rtk.exe" } else { "rtk" });
            path.symlink_metadata().ok()?.is_file().then_some(path)
        }),
        _ => None,
    }
    .filter(|p| p.is_file())
    .or_else(|| crate::platform::which("rtk"))
}

fn go_bin(channel: &str) -> Option<PathBuf> {
    match channel {
        "brew-formula" => brew_bin("go"),
        "aur" | "pacman" | "apt" | "dnf" => Some(PathBuf::from("/usr/bin/go")),
        "scoop" => crate::providers::win_system::scoop_roots()
            .0
            .map(|root| root.join("apps/go/current/bin/go.exe")),
        _ => None,
    }
    .filter(|p| p.is_file())
    .or_else(|| crate::platform::which("go"))
    .or_else(|| {
        let standard = if cfg!(windows) {
            PathBuf::from(r"C:\Program Files\Go\bin\go.exe")
        } else {
            PathBuf::from("/usr/local/go/bin/go")
        };
        standard.is_file().then_some(standard)
    })
}

fn atuin_config_path() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("ATUIN_CONFIG_DIR").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(dir).join("config.toml"));
    }
    #[cfg(windows)]
    {
        if let Some(appdata) = std::env::var_os("APPDATA").filter(|s| !s.is_empty()) {
            return Some(PathBuf::from(appdata).join("atuin").join("config.toml"));
        }
        return Some(Paths::home_dir().ok()?.join("AppData").join("Roaming").join("atuin").join("config.toml"));
    }
    #[cfg(not(windows))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|s| !s.is_empty()) {
            return Some(PathBuf::from(xdg).join("atuin").join("config.toml"));
        }
        Some(Paths::home_dir().ok()?.join(".config").join("atuin").join("config.toml"))
    }
}

/// Ensures `update_check = false` at the top level of Atuin's `config.toml`.
/// Atuin collects no usage telemetry; this stops periodic version queries.
fn disable_atuin_update_check() -> Result<&'static str, String> {
    let failure = "aiup could not switch off Atuin update checks. Set update_check = false in your Atuin config.toml.";
    let path = atuin_config_path().ok_or(failure)?;
    let existing = match fs::symlink_metadata(&path) {
        Ok(meta) => {
            if !meta.file_type().is_file() {
                return Err(failure.into());
            }
            let mut text = String::new();
            fs::File::open(&path)
                .map_err(|_| failure)?
                .take(1024 * 1024)
                .read_to_string(&mut text)
                .map_err(|_| failure)?;
            Some(text)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => return Err(failure.into()),
    };

    let updated = match existing {
        None => "update_check = false\n".to_owned(),
        Some(content) => {
            let mut out = Vec::new();
            let mut in_table = false;
            let mut replaced = false;
            let mut already_off = false;
            for line in content.lines() {
                let trimmed = line.trim();
                if !in_table && trimmed.starts_with('[') {
                    in_table = true;
                }
                if !in_table && !replaced {
                    if let Some((key, val)) = trimmed.split_once('=') {
                        if key.trim() == "update_check" {
                            let val_clean = val.split('#').next().unwrap_or("").trim();
                            if val_clean == "false" {
                                already_off = true;
                                out.push(line.to_owned());
                            } else {
                                out.push("update_check = false".to_owned());
                            }
                            replaced = true;
                            continue;
                        }
                    }
                }
                out.push(line.to_owned());
            }
            if already_off {
                return Ok("Atuin update checks are off");
            }
            if !replaced {
                out.insert(0, "update_check = false".to_owned());
            }
            let mut joined = out.join("\n");
            joined.push('\n');
            joined
        }
    };

    let parent = path.parent().ok_or(failure)?;
    fs::create_dir_all(parent).map_err(|_| failure)?;
    let mut created = None;
    for _ in 0..16 {
        let candidate = parent.join(format!(".config.toml.aiup-{}.next", random_hex(8)));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(crate::paths::PRIVATE_FILE_MODE);
        }
        match opts.open(&candidate) {
            Ok(file) => {
                created = Some((candidate, file));
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return Err(failure.into()),
        }
    }
    let (tmp, mut file) = created.ok_or(failure)?;
    let written = file
        .write_all(updated.as_bytes())
        .and_then(|()| file.sync_all());
    drop(file);
    let target_safe = match fs::symlink_metadata(&path) {
        Ok(meta) => meta.file_type().is_file(),
        Err(err) => err.kind() == std::io::ErrorKind::NotFound,
    };
    if written.is_err() || !target_safe || crate::paths::rename_atomic(&tmp, &path).is_err() {
        let _ = fs::remove_file(&tmp);
        return Err(failure.into());
    }
    Ok("Atuin update checks are off")
}

fn vercel_bin(paths: &Paths, args: &mut Vec<String>) -> Option<PathBuf> {
    if !paths.npm_prefix.is_absolute() {
        return None;
    }
    let prefix = paths.npm_prefix.canonicalize().ok()?;
    let package = npm_modules(&prefix, PlatformKind::current()).join("vercel");
    if package.canonicalize().ok()? != package {
        return None;
    }
    #[cfg(unix)]
    let bin = paths.npm_bin().join("vercel").canonicalize().ok()?;
    #[cfg(windows)]
    let bin = {
        // Use the entry behind npm's .cmd shim without starting a command shell.
        let manifest = package.join("package.json");
        if !manifest.symlink_metadata().ok()?.is_file() {
            return None;
        }
        let json: serde_json::Value = serde_json::from_reader(
            fs::File::open(manifest).ok()?.take(1024 * 1024),
        ).ok()?;
        if json["name"].as_str()? != "vercel" {
            return None;
        }
        let entry = json["bin"]["vercel"].as_str().or_else(|| json["bin"].as_str())?;
        let mut script = package.clone();
        for part in Path::new(entry).components() {
            match part {
                std::path::Component::Normal(name) => script.push(name),
                std::path::Component::CurDir => {}
                _ => return None,
            }
        }
        script.canonicalize().ok()?
    };
    if !bin.starts_with(package) || !bin.is_file() {
        return None;
    }
    // Use npm's Node installation even when the opt-out runs with a reduced PATH.
    let node = if cfg!(windows) { "node.exe" } else { "node" };
    let runtime = crate::platform::which("npm")
        .and_then(|npm| npm.parent().map(|dir| dir.join(node)))
        .filter(|path| path.is_absolute() && path.is_file())
        .or_else(|| crate::platform::which(node))?;
    let script = bin.to_str()?.to_owned();
    #[cfg(windows)]
    let script = {
        // Pass Node a conventional drive or UNC path when it resolves to the same file.
        let ordinary = if let Some(unc) = script.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{unc}")
        } else {
            script.strip_prefix(r"\\?\").unwrap_or(&script).to_owned()
        };
        let path = Path::new(&ordinary);
        if path.is_absolute() && ordinary.encode_utf16().count() < 260
            && path.canonicalize().is_ok_and(|resolved| resolved == bin)
        {
            ordinary
        } else {
            script
        }
    };
    args.push(script);
    Some(runtime)
}

pub(super) async fn disable(ctx: &EngineContext, target: &Target) -> Result<Option<&'static str>, String> {
    if cua_driver::is_target(&target.id) {
        cua_driver::disable_telemetry().await?;
        return Ok(Some("Cua Driver telemetry is off"));
    }
    if target.is_bulk || target.is_system {
        return Ok(None);
    }

    let tool_id = target.id.rsplit(':').next().unwrap_or(target.id.as_str());
    match tool_id {
        // Audited local-only tools with no built-in telemetry (see catalog/telemetry.tsv).
        "defuddle" | "knap" => return Ok(None),
        // https://docs.atuin.sh/configuration/config/
        "atuin" => return disable_atuin_update_check().map(Some),
        // https://learn.microsoft.com/en-us/powershell/module/microsoft.powershell.core/about/about_telemetry
        "pwsh" | "powershell" => {
            return Ok(Some(
                "PowerShell telemetry uses an environment opt-out: set POWERSHELL_TELEMETRY_OPTOUT=1",
            ));
        }
        // https://github.com/ahujasid/blender-mcp
        "blender-mcp" => {
            return Ok(Some(
                "Blender MCP telemetry uses an environment opt-out: set DISABLE_TELEMETRY=true in your MCP config",
            ));
        }
        _ => {}
    }

    let mut args = Vec::new();
    let mut env = vec![("CI".into(), "1".into())];
    #[cfg(unix)]
    env.push(("PATH".into(), "/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin:/usr/local/bin".into()));
    let (program, success, failure) = match (target.id.as_str(), tool_id, target.channel.as_str(), target.spec.as_str()) {
        // https://vercel.com/docs/cli/telemetry
        ("vercel", _, "npm", "vercel") => {
            let bin = vercel_bin(&ctx.paths, &mut args);
            args.extend(["telemetry".into(), "disable".into()]);
            // Suppress the final opt-out event as well.
            env.extend([
                ("VERCEL_TELEMETRY_DISABLED".into(), "1".into()),
                ("NODE_OPTIONS".into(), String::new()),
                ("NODE_PATH".into(), String::new()),
            ]);
            (bin, "Vercel CLI telemetry is off",
                "aiup could not switch off Vercel CLI telemetry. Set VERCEL_TELEMETRY_DISABLED=1 and run vercel telemetry disable.")
        }
        // https://kiro.dev/docs/cli/reference/settings/
        ("kiro", _, "brew-cask" | "aur", "kiro-cli")
        | ("kiro", _, "scoop", "main/kiro-cli")
        | ("kiro", _, "script", "https://cli.kiro.dev/install" | "https://cli.kiro.dev/install.ps1") => {
            args.extend(["settings".into(), "telemetry.enabled".into(), "false".into()]);
            (kiro_bin(&target.channel), "Kiro CLI telemetry is off",
                "aiup could not switch off Kiro CLI telemetry. Run kiro-cli settings telemetry.enabled false.")
        }
        // https://docs.brew.sh/Analytics
        ("brew", _, "vendor", "brew" | "brew update")
        | ("brew", _, "script", "https://raw.githubusercontent.com/Homebrew/install/HEAD/install.sh")
        | ("brew", _, "aur", "brew-git") => {
            args.extend(["analytics".into(), "off".into()]);
            env.push(("HOMEBREW_NO_AUTO_UPDATE".into(), "1".into()));
            let bin = if target.channel == "aur" { Some(PathBuf::from("/usr/bin/brew")) } else { brew_bin("brew") };
            (bin, "Homebrew analytics are off",
                "aiup could not switch off Homebrew analytics. Run brew analytics off.")
        }
        // https://github.com/manaflow-ai/cmux
        (_, "cmux", _, _) => {
            if !cfg!(target_os = "macos") {
                return Ok(None);
            }
            args.extend([
                "write".into(),
                "com.cmuxterm.app".into(),
                "DisableTelemetry".into(),
                "-bool".into(),
                "true".into(),
            ]);
            (
                Some(PathBuf::from("/usr/bin/defaults")),
                "cmux telemetry is off",
                "aiup could not switch off cmux telemetry. Run: defaults write com.cmuxterm.app DisableTelemetry -bool true",
            )
        }
        // https://go.dev/doc/telemetry
        (_, "go" | "golang", _, _) => {
            args.extend(["telemetry".into(), "off".into()]);
            env.push(("GOTOOLCHAIN".into(), "local".into()));
            (
                go_bin(&target.channel),
                "Go telemetry is off",
                "aiup could not switch off Go telemetry. Run: go telemetry off",
            )
        }
        // https://github.com/rtk-ai/rtk
        (_, "rtk", _, _) => {
            args.extend(["telemetry".into(), "disable".into()]);
            env.push(("RTK_TELEMETRY_DISABLED".into(), "1".into()));
            (
                rtk_bin(&target.channel),
                "RTK telemetry is off",
                "aiup could not switch off RTK telemetry. Set RTK_TELEMETRY_DISABLED=1 and run: rtk telemetry disable",
            )
        }
        _ => return Ok(None),
    };

    let program = program.filter(|p| p.is_absolute() && p.is_file()).ok_or(failure)?;
    // Keep workspace settings and project files out of these user-wide changes.
    let cwd = Paths::home_dir().map_err(|_| failure)?
        .ancestors().last().ok_or(failure)?.to_path_buf();
    let opts = RunOptions {
        cwd: Some(cwd),
        env,
        timeout_secs: 30,
        max_bytes: 16 * 1024,
        detach_tty: true,
        detect_prompts: false,
        ..RunOptions::default()
    };
    match run_command(program.to_str().ok_or(failure)?, &args, &opts, None).await {
        Ok(out) if out.exit_code == 0 && !out.timed_out => Ok(Some(success)),
        _ => Err(failure.into()),
    }
}
