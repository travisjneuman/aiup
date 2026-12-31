//! Save local opt-outs after a managed install or update.

use std::path::{Path, PathBuf};

use crate::model::{PlatformKind, Target};
use crate::paths::Paths;
use crate::platform::proc::{RunOptions, run_command};
use crate::providers::{cua_driver, lang_js::npm_modules};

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
        use std::io::Read;
        let manifest = package.join("package.json");
        if !manifest.symlink_metadata().ok()?.is_file() {
            return None;
        }
        let json: serde_json::Value = serde_json::from_reader(
            std::fs::File::open(manifest).ok()?.take(1024 * 1024),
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

    let mut args = Vec::new();
    let mut env = vec![("CI".into(), "1".into())];
    #[cfg(unix)]
    env.push(("PATH".into(), "/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin:/usr/local/bin".into()));
    let (program, success, failure) = match (target.id.as_str(), target.channel.as_str(), target.spec.as_str()) {
        // https://vercel.com/docs/cli/telemetry
        ("vercel", "npm", "vercel") => {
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
        ("kiro", "brew-cask" | "aur", "kiro-cli")
        | ("kiro", "scoop", "main/kiro-cli")
        | ("kiro", "script", "https://cli.kiro.dev/install" | "https://cli.kiro.dev/install.ps1") => {
            args.extend(["settings".into(), "telemetry.enabled".into(), "false".into()]);
            (kiro_bin(&target.channel), "Kiro CLI telemetry is off",
                "aiup could not switch off Kiro CLI telemetry. Run kiro-cli settings telemetry.enabled false.")
        }
        // https://docs.brew.sh/Analytics
        ("brew", "vendor", "brew" | "brew update")
        | ("brew", "script", "https://raw.githubusercontent.com/Homebrew/install/HEAD/install.sh")
        | ("brew", "aur", "brew-git") => {
            args.extend(["analytics".into(), "off".into()]);
            env.push(("HOMEBREW_NO_AUTO_UPDATE".into(), "1".into()));
            let bin = if target.channel == "aur" { Some(PathBuf::from("/usr/bin/brew")) } else { brew_bin("brew") };
            (bin, "Homebrew analytics are off",
                "aiup could not switch off Homebrew analytics. Run brew analytics off.")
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
