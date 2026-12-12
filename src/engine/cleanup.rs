//! Post-update cache cleanup and ownership-checked macOS cleanup.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use walkdir::WalkDir;

use crate::error::{AiupError, Result};
use crate::paths::Paths;
use crate::platform::{self, proc::{RunOptions, run_command}};
#[cfg(target_os = "macos")]
use crate::redact::sanitize_and_redact;

use super::EngineContext;

const DAY: Duration = Duration::from_secs(86_400);

struct CacheTask {
    program: &'static str,
    locate: &'static [&'static str],
    prune: &'static [&'static str],
    cwd: Option<PathBuf>,
}

pub async fn run_cache_cleanup(ctx: &EngineContext) -> Result<u64> {
    if !ctx.config.cleanup_caches || ctx.prefs.cleanup != "auto" || ctx.provider_ctx.dry_run {
        return Ok(0);
    }
    let home = Paths::home_dir()?;
    let candidates = [
        CacheTask { program: "brew", locate: &["--cache"], prune: &["cleanup", "--prune=all"], cwd: None },
        CacheTask { program: "npm", locate: &["config", "get", "cache"], prune: &["cache", "clean", "--force", "--loglevel=error"], cwd: Some(home.clone()) },
        CacheTask { program: "uv", locate: &["cache", "dir"], prune: &["cache", "prune"], cwd: Some(home.clone()) },
        CacheTask { program: "pnpm", locate: &["store", "path"], prune: &["store", "prune"], cwd: Some(home.clone()) },
    ];
    let mut freed: u64 = 0;
    for task in candidates {
        if platform::which(task.program).is_none() || has_active_manager(task.program) {
            continue;
        }
        let stamp = ctx.paths.state_dir.join("pnpm-store-prune.stamp");
        let _pnpm_lock = if task.program == "pnpm" {
            Paths::ensure_private_dir(&ctx.paths.state_dir)?;
            let lock = ctx.paths.state_dir.join("pnpm-store-prune.lock");
            match PidLock::open(lock) {
                Ok(lock) => Some(lock),
                Err(err) => match err {
                    AiupError::Io(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                    other => return Err(other),
                },
            }
        } else {
            None
        };
        if task.program == "pnpm" {
            migrate_pnpm_stamp(&stamp)?;
            if fresh(&stamp) { continue; }
        }
        let mut options = RunOptions {
            cwd: task.cwd,
            timeout_secs: ctx.config.run_provider_timeout.max(1),
            max_bytes: 32 * 1024,
            detach_tty: true,
            detect_prompts: false,
            ..RunOptions::default()
        };
        if task.program == "brew" {
            options.env.push(("HOMEBREW_NO_AUTO_UPDATE".into(), "1".into()));
        }
        let locate = task.locate.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        let Ok(output) = run_command(task.program, &locate, &options, None).await else { continue };
        if output.exit_code != 0 || output.timed_out {
            continue;
        }
        let Some(dir) = cache_path(output.stdout.trim(), &home) else { continue };
        if !dir.is_dir() {
            if task.program == "pnpm" {
                Paths::write_private_atomic(&stamp, b"")?;
            }
            continue;
        }
        let before = size(&dir).await;
        options.timeout_secs = 600;
        let prune = task.prune.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        let Ok(output) = run_command(task.program, &prune, &options, None).await else { continue };
        let after = size(&dir).await;
        freed = freed.saturating_add(before.saturating_sub(after));
        if task.program == "pnpm" && output.exit_code == 0 && !output.timed_out {
            Paths::write_private_atomic(&stamp, b"")?;
        }
    }
    Ok(freed)
}

pub(crate) struct PidLock {
    path: PathBuf,
    file: File,
}

impl PidLock {
    pub(crate) fn open(path: PathBuf) -> Result<Self> {
        let busy = || io::Error::new(io::ErrorKind::AlreadyExists, "An aiup lock already exists.");
        let mut options = OpenOptions::new();
        options.read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(crate::paths::PRIVATE_FILE_MODE)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // Allow the owner to remove the path while its handle still excludes other readers and writers.
            const FILE_SHARE_DELETE: u32 = 4;
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            options.share_mode(FILE_SHARE_DELETE).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        let (mut file, created) = match options.create_new(true).open(&path) {
            Ok(file) => (file, true),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                let file = options.create_new(false).open(&path).map_err(|err| {
                    if err.kind() == io::ErrorKind::NotFound {
                        return busy();
                    }
                    #[cfg(windows)]
                    if err.raw_os_error() == Some(32) { // ERROR_SHARING_VIOLATION
                        return busy();
                    }
                    err
                })?;
                (file, false)
            }
            #[cfg(windows)]
            Err(err) if err.raw_os_error() == Some(32) => return Err(busy().into()),
            Err(err) => return Err(err.into()),
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.len() > 64 {
            return Err(busy().into());
        }
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            use std::os::unix::fs::MetadataExt;
            // Serialize takeover on the existing inode. A stale owner can never
            // cause two contenders to unlink and recreate each other's locks.
            let flags = if created { libc::LOCK_EX } else { libc::LOCK_EX | libc::LOCK_NB };
            // SAFETY: the File keeps this descriptor open for the lifetime of the lock.
            if unsafe { libc::flock(file.as_raw_fd(), flags) } != 0 {
                let err = io::Error::last_os_error();
                return Err(if err.kind() == io::ErrorKind::WouldBlock { busy() } else { err }.into());
            }
            let current = fs::symlink_metadata(&path).map_err(|err| {
                if err.kind() == io::ErrorKind::NotFound { busy() } else { err }
            })?;
            if (metadata.dev(), metadata.ino()) != (current.dev(), current.ino()) {
                return Err(busy().into());
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
            if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(busy().into());
            }
        }
        if !created {
            let mut text = String::new();
            (&mut file).take(64).read_to_string(&mut text)?;
            let pid = text.trim().parse::<u32>().ok().filter(|pid| *pid > 0);
            if pid.is_none_or(platform::pid_alive) {
                return Err(busy().into());
            }
        }
        let mut lock = Self { path, file };
        let marker = format!("{:010}\n", std::process::id());
        lock.file.seek(SeekFrom::Start(0))?;
        lock.file.write_all(marker.as_bytes())?;
        lock.file.set_len(marker.len() as u64)?;
        Ok(lock)
    }
}

impl Drop for PidLock {
    fn drop(&mut self) { let _ = fs::remove_file(&self.path); }
}

fn has_active_manager(manager: &str) -> bool {
    let aliases: &[&str] = match manager {
        "npm" => &["npm", "npm-cli.js", "npx"],
        "pnpm" => &["pnpm", "pnpm.cjs", "pnpm.js"],
        "uv" => &["uv", "uvx"],
        _ => &["brew"],
    };
    platform::running_process_names().into_iter().any(|name| {
        let name = name.to_ascii_lowercase();
        aliases.contains(&name.strip_suffix(".exe").unwrap_or(&name))
    })
}

fn cache_path(value: &str, home: &Path) -> Option<PathBuf> {
    let path = PathBuf::from(value);
    if value.chars().any(char::is_control) || !path.is_absolute()
        || path.parent().is_none_or(|parent| parent.parent().is_none()) || path == home
    {
        return None;
    }
    if !path.exists() { return Some(path); }
    if fs::symlink_metadata(&path).ok()?.file_type().is_symlink() { return None; }
    let canonical = path.canonicalize().ok()?;
    if home.starts_with(&canonical) || canonical.parent().is_none_or(|parent| parent.parent().is_none()) {
        return None;
    }
    Some(canonical)
}

async fn size(path: &Path) -> u64 {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        WalkDir::new(path).follow_links(false).same_file_system(true).into_iter()
            .filter_map(std::result::Result::ok).filter_map(|entry| {
                let meta = entry.metadata().ok()?;
                if !meta.is_file() { return None; }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    Some(meta.blocks().saturating_mul(512))
                }
                #[cfg(not(unix))]
                { Some(meta.len()) }
            }).fold(0u64, u64::saturating_add)
    }).await.unwrap_or(0)
}

fn fresh(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| {
        meta.is_file() && meta.modified().is_ok_and(|at| at.elapsed().unwrap_or_default() < DAY)
    })
}

fn migrate_pnpm_stamp(stamp: &Path) -> Result<()> {
    let legacy = stamp.with_file_name("pnpm-store-prune.stamp.stamp");
    match fs::symlink_metadata(&legacy) {
        Ok(meta) if meta.is_file() => {
            let current = fs::symlink_metadata(stamp).ok();
            let legacy_time = meta.modified().ok();
            if current.as_ref().is_some_and(|meta| !meta.is_file()) { return Ok(()); }
            if current.as_ref().and_then(|meta| meta.modified().ok()) >= legacy_time && current.is_some() {
                fs::remove_file(&legacy)?;
            } else {
                fs::rename(&legacy, stamp)?;
            }
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub async fn run_macos_cleanup(ctx: &EngineContext, _target: &str, _apply: bool) -> Result<String> {
    Err(AiupError::PlatformUnsupported(format!(
        "App cleanup is available on macOS. On {}, remove the app with its original package manager.",
        ctx.provider_ctx.platform
    )))
}

#[cfg(target_os = "macos")]
#[derive(Default, serde::Deserialize, serde::Serialize)]
#[serde(default)]
struct ObservedBundle {
    bundle_ids: Vec<String>,
    paths: Vec<PathBuf>,
}

#[cfg(target_os = "macos")]
fn observed_casks(ctx: &EngineContext) -> Result<std::collections::BTreeMap<String, ObservedBundle>> {
    let path = ctx.paths.observed_bundles_file();
    let bytes = match super::prefs::read_bounded(&path)? {
        Some(bytes) => Some(bytes),
        None => super::prefs::read_bounded(&ctx.paths.state_dir.join("app-ownership.json"))?,
    };
    Ok(bytes.map(|bytes| serde_json::from_slice(&bytes)).transpose()?.unwrap_or_default())
}

#[cfg(target_os = "macos")]
pub(crate) async fn observe_macos_casks(ctx: &EngineContext) -> Result<()> {
    let Some(provider) = ctx.registry.get("brew-cask") else { return Ok(()) };
    if !provider.is_available(&ctx.provider_ctx).await { return Ok(()); }
    let records = provider.extras(&ctx.provider_ctx).await?;
    let mut observed = observed_casks(ctx)?;
    let mut changed = false;
    for record in records {
        let Some(path) = record.path else { continue };
        if !path.is_absolute() || path.extension().and_then(|v| v.to_str()) != Some("app")
            || !fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir())
        {
            continue;
        }
        let Some(id) = crate::platform::plist::read_app_info(&path).ok()
            .and_then(|info| info.bundle_id).filter(|id| safe_bundle_id(id)) else { continue };
        let app = observed.entry(record.name).or_default();
        if !app.paths.contains(&path) {
            app.paths.push(path);
            changed = true;
        }
        if !app.bundle_ids.contains(&id) {
            app.bundle_ids.push(id);
            changed = true;
        }
    }
    if changed {
        Paths::write_private_atomic(&ctx.paths.observed_bundles_file(), &serde_json::to_vec(&observed)?)?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub async fn run_macos_cleanup(ctx: &EngineContext, target: &str, apply: bool) -> Result<String> {
    use std::collections::{BTreeMap, BTreeSet};
    use crate::platform::plist::read_app_info;
    use crate::platform::proc::run_read;

    let by_brew = target == "homebrew" || target.starts_with("bc:");
    if !by_brew && !target.starts_with("di:app:") {
        return Err(AiupError::Usage("Use aiup cleanup homebrew, bc:<name>, or di:app:<bundle-id>".into()));
    }
    let home = Paths::home_dir()?;
    let observed = if by_brew {
        observed_casks(ctx)?
    } else {
        BTreeMap::new()
    };
    let mut candidates = BTreeSet::new();
    let mut records = Vec::new();
    if by_brew {
        let provider = ctx.registry.get("brew-cask").ok_or_else(|| AiupError::PlatformUnsupported("Homebrew is unavailable.".into()))?;
        let installed = provider.extras(&ctx.provider_ctx).await?;
        for (token, record) in &observed {
            if !super::prefs::valid_package(token) { continue; }
            if target != "homebrew" && !target.strip_prefix("bc:").is_some_and(|selected| {
                selected == token || token.rsplit('/').next() == Some(selected)
            }) {
                continue;
            }
            if record.paths.is_empty() || record.bundle_ids.is_empty()
                || !installed.iter().any(|cask| cask.name == *token || cask.name.rsplit('/').next() == Some(token.as_str()))
                || record.paths.iter().any(|path| {
                    !path.is_absolute() || path.extension().and_then(|v| v.to_str()) != Some("app")
                        || !matches!(fs::symlink_metadata(path), Err(err) if err.kind() == std::io::ErrorKind::NotFound)
                })
            {
                continue;
            }
            for id in &record.bundle_ids {
                records.push((token.as_str(), id.as_str()));
            }
        }
    } else if let Some(id) = target.strip_prefix("di:app:") {
        records.push((target, id));
    }

    for (name, id) in records {
        if !safe_bundle_id(id) {
            if target != "homebrew" { return Err(AiupError::Usage("Invalid macOS bundle identifier".into())); }
            continue;
        }
        let query = format!("kMDItemCFBundleIdentifier == '{id}'");
        let output = run_read("/usr/bin/mdfind", &[&query], 10, 128 * 1024).await?;
        if output.exit_code != 0 || output.timed_out || output.stdout.len() >= 128 * 1024 {
            return Err(AiupError::Other("Spotlight could not complete the bundle location check.".into()));
        }
        let mut apps: BTreeSet<PathBuf> = output.stdout.lines().map(PathBuf::from).filter(|path| {
            path.is_dir() && path.extension().and_then(|v| v.to_str()) == Some("app")
        }).collect();
        for root in [PathBuf::from("/Applications"), home.join("Applications"), home.join("Desktop"), home.join("Downloads")] {
            if !root.is_dir() { continue; }
            for entry in WalkDir::new(root).follow_links(false).max_depth(3).into_iter()
                .filter_entry(|entry| {
                    !entry.path().ancestors().skip(1).any(|parent| {
                        parent.extension().and_then(|v| v.to_str()) == Some("app")
                    })
                })
            {
                let entry = entry.map_err(|err| AiupError::Other(format!("Could not finish the app location scan. {err}")))?;
                if entry.file_type().is_dir() && entry.path().extension().and_then(|v| v.to_str()) == Some("app")
                    && read_app_info(entry.path()).is_ok_and(|info| info.bundle_id.as_deref() == Some(id))
                {
                    apps.insert(entry.into_path());
                }
            }
        }

        if by_brew {
            if !apps.is_empty() { continue; }
        } else {
            let allowed = |path: &Path| {
                [PathBuf::from("/Applications"), home.join("Applications")].iter().any(|root| {
                    path.starts_with(root) && path.canonicalize().is_ok_and(|actual| actual.starts_with(root))
                })
            };
            if apps.len() != 1 { continue; }
            let app = apps.into_iter().next().expect("one app");
            if !allowed(&app) || !fs::symlink_metadata(&app).is_ok_and(|meta| meta.is_dir())
                || !read_app_info(&app).is_ok_and(|info| info.bundle_id.as_deref() == Some(id))
                || platform::running_app_paths().iter().any(|path| path.starts_with(&app))
            {
                continue;
            }
            let inventory = crate::detect::collect_inventory(&ctx.provider_ctx, &ctx.catalog, &ctx.registry, true).await?;
            if !inventory.items.iter().any(|item| item.kind == "detected" && !item.managed
                && item.path.as_deref().is_some_and(|path| path.canonicalize().ok() == app.canonicalize().ok()))
            {
                return Err(AiupError::Usage("Use the original package manager to remove this app".into()));
            }
            candidates.insert((name, app));
        }

        for (subdir, leaf) in [
            ("Application Support", id.to_owned()), ("Caches", id.to_owned()), ("Logs", id.to_owned()),
            ("Preferences", format!("{id}.plist")), ("Saved Application State", format!("{id}.savedState")),
            ("Containers", id.to_owned()),
        ] {
            let parent = home.join("Library").join(subdir);
            let path = parent.join(leaf);
            if parent.canonicalize().is_ok_and(|resolved| resolved == parent)
                && fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file() || meta.is_dir())
            {
                candidates.insert((name, path));
            }
        }
    }
    if candidates.is_empty() {
        return Ok("No confirmed cleanup candidates.\n".into());
    }
    let apply = apply && !ctx.provider_ctx.dry_run;
    let mut lines = Vec::new();
    let mut log = if apply { super::history::RunLog::open(&ctx.paths).ok() } else { None };
    let mut rows = Vec::new();
    let mut failure = None;
    for (name, path) in candidates {
        if apply {
            let tool = if by_brew { format!("bc:{name}") } else { target.to_owned() };
            match platform::move_to_trash(&path) {
                Ok(()) => {
                    let line = format!("{name}: moved {} to Trash.", sanitize_and_redact(&path.display().to_string()));
                    if let Some(log) = &mut log { let _ = log.line(&tool, &line); }
                    lines.push(line);
                    rows.push(crate::model::ToolResult {
                        tool, result: "cleaned".into(), note: "Moved one confirmed item to Trash.".into(),
                        ..crate::model::ToolResult::default()
                    });
                }
                Err(err) => {
                    let note = sanitize_and_redact(&err.to_string());
                    if let Some(log) = &mut log { let _ = log.line(&tool, &note); }
                    rows.push(crate::model::ToolResult {
                        tool, result: "failed".into(), note,
                        ..crate::model::ToolResult::default()
                    });
                    failure = Some(err);
                    break;
                }
            }
        } else {
            lines.push(format!("{name}: {}", sanitize_and_redact(&path.display().to_string())));
        }
    }
    if let Some(mut log) = log {
        let report = super::RunReport {
            mode: "cleanup".into(), schema: super::report::RUN_SCHEMA.into(),
            platform: ctx.provider_ctx.platform.to_string(),
            counts: super::report::tally(rows.iter().map(|row| row.result.as_str())),
            log: Some(log.path.display().to_string()), tools: rows,
            exit_code: i32::from(failure.is_some()),
            ..super::RunReport::default()
        };
        let _ = log.finish(ctx, &report);
    }
    if let Some(error) = failure {
        return Err(AiupError::Other(format!("Moved {} items to Trash before cleanup stopped. {error}", lines.len())));
    }
    Ok(lines.join("\n") + "\n")
}

#[cfg(target_os = "macos")]
fn safe_bundle_id(id: &str) -> bool {
    id.contains('.') && !id.starts_with('.') && !id.contains("..") && id.len() <= 255
        && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}
