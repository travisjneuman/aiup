//! Post-update cache cleanup and ownership-checked macOS cleanup.

use std::collections::{BTreeSet, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::task::JoinSet;
use walkdir::WalkDir;

use crate::error::{AiupError, Result};
use crate::paths::Paths;
use crate::platform::{self, proc::{RunOptions, run_command}};

use super::EngineContext;

const DAY: Duration = Duration::from_secs(86_400);

struct CacheTask {
    program: &'static str,
    locate: &'static [&'static str],
    prune: &'static [&'static str],
    cwd: Option<PathBuf>,
}

fn cache_task_matches(program: &str, updated_channels: &BTreeSet<String>) -> bool {
    match program {
        "brew" => updated_channels.contains("brew") || updated_channels.contains("brew-cask"),
        other => updated_channels.contains(other),
    }
}

pub async fn run_cache_cleanup(
    ctx: &EngineContext,
    updated_channels: &BTreeSet<String>,
) -> Result<u64> {
    if !ctx.config.cleanup_caches
        || ctx.prefs.cleanup != "auto"
        || ctx.provider_ctx.dry_run
        || updated_channels.is_empty()
    {
        return Ok(0);
    }
    let home = Paths::home_dir()?;
    let candidates = [
        CacheTask { program: "brew", locate: &["--cache"], prune: &["cleanup", "--prune=all"], cwd: None },
        CacheTask { program: "npm", locate: &["config", "get", "cache"], prune: &["cache", "clean", "--force", "--loglevel=error"], cwd: Some(home.clone()) },
        CacheTask { program: "uv", locate: &["cache", "dir"], prune: &["cache", "prune"], cwd: Some(home.clone()) },
        CacheTask { program: "pnpm", locate: &["store", "path"], prune: &["store", "prune"], cwd: Some(home.clone()) },
    ];
    let available: Vec<_> = candidates
        .into_iter()
        .filter(|task| {
            cache_task_matches(task.program, updated_channels)
                && platform::which(task.program).is_some()
        })
        .collect();
    if available.is_empty() {
        return Ok(0);
    }
    let running: HashSet<String> = tokio::task::spawn_blocking(platform::running_process_names)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|name| {
            let lower = name.to_ascii_lowercase();
            lower.strip_suffix(".exe").unwrap_or(&lower).to_owned()
        })
        .collect();
    let eligible: Vec<_> = available
        .into_iter()
        .filter(|task| !has_active_manager(task.program, &running))
        .collect();
    if eligible.is_empty() {
        return Ok(0);
    }

    let state_dir = ctx.paths.state_dir.clone();
    let locate_timeout = ctx.config.run_provider_timeout.max(1);
    let mut tasks = JoinSet::new();
    for task in eligible {
        let home = home.clone();
        let state_dir = state_dir.clone();
        tasks.spawn(async move {
            let stamp = if task.program == "pnpm" {
                Some(state_dir.join("pnpm-store-prune.stamp"))
            } else {
                None
            };
            let _pnpm_lock = if task.program == "pnpm" {
                Paths::ensure_private_dir(&state_dir)?;
                let lock = state_dir.join("pnpm-store-prune.lock");
                match PidLock::open(lock) {
                    Ok(lock) => Some(lock),
                    Err(err) => match err {
                        AiupError::Io(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                            return Ok::<u64, AiupError>(0);
                        }
                        other => return Err(other),
                    },
                }
            } else {
                None
            };
            if let Some(stamp) = &stamp {
                migrate_pnpm_stamp(stamp)?;
                if fresh(stamp) {
                    return Ok(0);
                }
            }
            let mut options = RunOptions {
                cwd: task.cwd,
                timeout_secs: locate_timeout,
                max_bytes: 32 * 1024,
                detach_tty: true,
                detect_prompts: false,
                ..RunOptions::default()
            };
            if task.program == "brew" {
                options.env.push(("HOMEBREW_NO_AUTO_UPDATE".into(), "1".into()));
                options.env.push(("HOMEBREW_NO_ENV_HINTS".into(), "1".into()));
            }
            let locate = task.locate.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
            let Ok(output) = run_command(task.program, &locate, &options, None).await else {
                return Ok(0);
            };
            if output.exit_code != 0 || output.timed_out {
                return Ok(0);
            }
            let Some(dir) = cache_path(output.stdout.trim(), &home) else {
                return Ok(0);
            };
            if !dir.is_dir() {
                if let Some(stamp) = &stamp {
                    Paths::write_private_atomic(stamp, b"")?;
                }
                return Ok(0);
            }
            let before = size(&dir).await;
            options.timeout_secs = 600;
            let prune = task.prune.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
            let Ok(output) = run_command(task.program, &prune, &options, None).await else {
                return Ok(0);
            };
            let after = size(&dir).await;
            if let Some(stamp) = &stamp {
                if output.exit_code == 0 && !output.timed_out {
                    Paths::write_private_atomic(stamp, b"")?;
                }
            }
            Ok(before.saturating_sub(after))
        });
    }

    let mut freed: u64 = 0;
    let mut first_err: Option<AiupError> = None;
    while let Some(joined) = tasks.join_next().await {
        match joined {
            Ok(Ok(bytes)) => freed = freed.saturating_add(bytes),
            Ok(Err(err)) => {
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
            Err(err) => {
                if first_err.is_none() {
                    first_err = Some(AiupError::Other(format!("Cache cleanup task failed. {err}")));
                }
            }
        }
    }
    if let Some(err) = first_err {
        return Err(err);
    }
    Ok(freed)
}

pub(crate) struct PidLock {
    #[cfg(unix)]
    path: PathBuf,
    file: File,
}

#[cfg(windows)]
fn is_windows_delete_pending(path: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_ALL: u32 = 1 | 2 | 4;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const ERROR_ACCESS_DENIED: i32 = 5;
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    matches!(
        OpenOptions::new()
            .access_mode(0)
            .share_mode(FILE_SHARE_ALL)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path),
        Err(err) if err.raw_os_error() == Some(ERROR_ACCESS_DENIED)
    )
}

impl PidLock {
    pub(crate) fn open(path: PathBuf) -> Result<Self> {
        let busy = || io::Error::new(io::ErrorKind::AlreadyExists, "An aiup lock already exists.");
        #[cfg(unix)]
        let file = {
            use std::os::fd::AsRawFd;
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

            const RETRY_DELAYS_MS: &[u64] = &[2, 5, 10, 20];
            let mut attempt = 0usize;
            loop {
                let mut options = OpenOptions::new();
                options
                    .read(true)
                    .write(true)
                    .mode(crate::paths::PRIVATE_FILE_MODE)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
                let file = match options.create_new(true).open(&path) {
                    Ok(file) => file,
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                        match options.create_new(false).open(&path) {
                            Ok(file) => file,
                            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                                if attempt < RETRY_DELAYS_MS.len() {
                                    std::thread::sleep(Duration::from_millis(RETRY_DELAYS_MS[attempt]));
                                    attempt += 1;
                                    continue;
                                }
                                return Err(busy().into());
                            }
                            Err(err) => return Err(err.into()),
                        }
                    }
                    Err(err) => return Err(err.into()),
                };
                let metadata = file.metadata()?;
                if !metadata.is_file() || metadata.len() > 64 {
                    return Err(busy().into());
                }
                // Acquire a non-blocking exclusive lock on the opened inode. Because the
                // kernel releases flock automatically when any holder exits, a successful
                // lock plus inode verification proves no active holder exists without
                // blocking indefinitely or rejecting a newly created empty lock file.
                // SAFETY: the File keeps this descriptor open for the lifetime of the lock.
                loop {
                    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                        break;
                    }
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(if err.kind() == io::ErrorKind::WouldBlock { busy() } else { err }.into());
                }
                let current = match fs::symlink_metadata(&path) {
                    Ok(current) => current,
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {
                        if attempt < RETRY_DELAYS_MS.len() {
                            std::thread::sleep(Duration::from_millis(RETRY_DELAYS_MS[attempt]));
                            attempt += 1;
                            continue;
                        }
                        return Err(busy().into());
                    }
                    Err(err) => return Err(err.into()),
                };
                if (metadata.dev(), metadata.ino()) != (current.dev(), current.ino()) {
                    if attempt < RETRY_DELAYS_MS.len() {
                        std::thread::sleep(Duration::from_millis(RETRY_DELAYS_MS[attempt]));
                        attempt += 1;
                        continue;
                    }
                    return Err(busy().into());
                }
                break file;
            }
        };
        #[cfg(windows)]
        let file = {
            use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

            // Keep the lock file in place on Windows. Only a live, exclusive
            // handle confers ownership, so a crash cannot leave it locked.
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
            const ERROR_ACCESS_DENIED: i32 = 5;
            const ERROR_SHARING_VIOLATION: i32 = 32;
            const RETRY_DELAYS_MS: &[u64] = &[2, 5, 10, 20, 40];

            let mut attempt = 0usize;
            let mut retried_race = false;
            loop {
                let mut options = OpenOptions::new();
                options
                    .read(true)
                    .write(true)
                    .share_mode(0)
                    .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
                let file = match options.create_new(true).open(&path) {
                    Ok(file) => file,
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                        match options.create_new(false).open(&path) {
                            Ok(file) => file,
                            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                                if attempt < RETRY_DELAYS_MS.len() {
                                    std::thread::sleep(Duration::from_millis(RETRY_DELAYS_MS[attempt]));
                                    attempt += 1;
                                    continue;
                                }
                                return Err(busy().into());
                            }
                            Err(err) if err.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => {
                                return Err(busy().into());
                            }
                            Err(err) if err.raw_os_error() == Some(ERROR_ACCESS_DENIED) => {
                                if is_windows_delete_pending(&path) {
                                    if attempt < RETRY_DELAYS_MS.len() {
                                        std::thread::sleep(Duration::from_millis(RETRY_DELAYS_MS[attempt]));
                                        attempt += 1;
                                        continue;
                                    }
                                    return Err(busy().into());
                                }
                                if !retried_race {
                                    retried_race = true;
                                    continue;
                                }
                                return Err(err.into());
                            }
                            Err(err) => return Err(err.into()),
                        }
                    }
                    Err(err) if err.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => {
                        return Err(busy().into());
                    }
                    Err(err) if err.raw_os_error() == Some(ERROR_ACCESS_DENIED) => {
                        if is_windows_delete_pending(&path) {
                            if attempt < RETRY_DELAYS_MS.len() {
                                std::thread::sleep(Duration::from_millis(RETRY_DELAYS_MS[attempt]));
                                attempt += 1;
                                continue;
                            }
                            return Err(busy().into());
                        }
                        if !retried_race {
                            retried_race = true;
                            continue;
                        }
                        return Err(err.into());
                    }
                    Err(err) => return Err(err.into()),
                };
                let metadata = file.metadata()?;
                if !metadata.is_file()
                    || metadata.len() > 64
                    || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
                {
                    return Err(busy().into());
                }
                break file;
            }
        };
        let mut lock = Self {
            #[cfg(unix)]
            path,
            file,
        };
        let marker = format!("{:010}\n", std::process::id());
        lock.file.seek(SeekFrom::Start(0))?;
        lock.file.write_all(marker.as_bytes())?;
        lock.file.set_len(marker.len() as u64)?;
        Ok(lock)
    }
}

impl Drop for PidLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let same_inode = self.file.metadata().ok().zip(fs::symlink_metadata(&self.path).ok())
                .is_some_and(|(held, current)| (held.dev(), held.ino()) == (current.dev(), current.ino()));
            if same_inode {
                let _ = fs::remove_file(&self.path);
            }
        }
        #[cfg(windows)]
        let _ = self.file.set_len(0);
    }
}

fn has_active_manager(manager: &str, running: &HashSet<String>) -> bool {
    let aliases: &[&str] = match manager {
        "npm" => &["npm", "npm-cli.js", "npx"],
        "pnpm" => &["pnpm", "pnpm.cjs", "pnpm.js"],
        "uv" => &["uv", "uvx"],
        _ => &["brew"],
    };
    aliases.iter().any(|alias| running.contains(*alias))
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
pub(crate) async fn observe_macos_casks(ctx: &EngineContext) -> Result<()> {
    macos_cleanup::observe_macos_casks(ctx).await
}

#[cfg(target_os = "macos")]
pub async fn run_macos_cleanup(ctx: &EngineContext, target: &str, apply: bool) -> Result<String> {
    macos_cleanup::run_macos_cleanup(ctx, target, apply).await
}

#[cfg(target_os = "macos")]
mod macos_cleanup {
    use std::collections::{BTreeMap, BTreeSet, HashSet};
    use std::fs;
    use std::io;
    use std::path::{Component, Path, PathBuf};
    use std::time::Instant;

    use serde_json::Value;
    use walkdir::WalkDir;

    use crate::error::{AiupError, Result};
    use crate::model::{PlatformKind, ToolResult};
    use crate::paths::Paths;
    use crate::platform::{
        self,
        plist::read_app_info,
        proc::{RunOptions, run_command, run_read},
    };
    use crate::redact::sanitize_and_redact;
    use crate::versions::version_cmp;

    use super::super::{EngineContext, RunReport, history, prefs, report};

    const MAX_OBSERVED_CASKS: usize = 2048;
    const MAX_OBSERVED_PER_CASK: usize = 32;
    const MDFIND_MAX_BYTES: usize = 128 * 1024;

    #[derive(Default, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
    #[serde(default)]
    struct ObservedBundle {
        bundle_ids: Vec<String>,
        paths: Vec<PathBuf>,
    }

    struct InstalledCask {
        full_name: String,
        destinations: Option<Vec<PathBuf>>,
    }

    struct AppScan {
        by_bundle_id: BTreeMap<String, BTreeSet<PathBuf>>,
        running_app_paths: Vec<PathBuf>,
        running_bundle_ids: BTreeSet<String>,
    }

    fn observed_casks(ctx: &EngineContext) -> Result<BTreeMap<String, ObservedBundle>> {
        let path = ctx.paths.observed_bundles_file();
        let bytes = match prefs::read_bounded(&path)? {
            Some(bytes) => Some(bytes),
            None => prefs::read_bounded(&ctx.paths.state_dir.join("app-ownership.json"))?,
        };
        Ok(bytes.map(|bytes| serde_json::from_slice(&bytes)).transpose()?.unwrap_or_default())
    }

    fn write_bounded_observed(
        path: &Path,
        observed: &mut BTreeMap<String, ObservedBundle>,
    ) -> Result<()> {
        normalize_observed(observed);
        let mut bytes = serde_json::to_vec(observed)?;
        while bytes.len() > prefs::MAX_STATE_BYTES && !observed.is_empty() {
            let _ = observed.pop_last();
            bytes = serde_json::to_vec(observed)?;
        }
        if bytes.len() > prefs::MAX_STATE_BYTES {
            return Err(AiupError::Config("Observed bundle records exceed 1 MiB.".into()));
        }
        Paths::write_private_atomic(path, &bytes)
    }

    fn normalize_observed(observed: &mut BTreeMap<String, ObservedBundle>) {
        observed.retain(|token, record| {
            if !valid_brew_token(token) {
                return false;
            }
            record.paths.retain(|path| valid_app_path(path));
            record.paths.sort();
            record.paths.dedup();
            record.paths.truncate(MAX_OBSERVED_PER_CASK);

            record.bundle_ids.retain(|id| safe_bundle_id(id));
            record.bundle_ids.sort();
            record.bundle_ids.dedup();
            record.bundle_ids.truncate(MAX_OBSERVED_PER_CASK);

            !record.paths.is_empty() && !record.bundle_ids.is_empty()
        });
        while observed.len() > MAX_OBSERVED_CASKS {
            let _ = observed.pop_last();
        }
    }

    fn is_app_path(path: &Path) -> bool {
        path.extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
    }

    fn valid_app_path(path: &Path) -> bool {
        path.is_absolute()
            && is_app_path(path)
            && path.file_name().is_some()
            && !path.components().any(|part| matches!(part, Component::ParentDir))
            && !path.to_string_lossy().chars().any(char::is_control)
    }

    fn valid_brew_token(name: &str) -> bool {
        !name.is_empty()
            && !name.starts_with('-')
            && !name.starts_with('/')
            && name.split('/').all(|part| {
                !matches!(part, "" | "." | "..")
                    && part.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.@+".contains(&b))
            })
    }

    fn safe_bundle_id(id: &str) -> bool {
        id.contains('.')
            && !id.starts_with('.')
            && !id.contains("..")
            && id.len() <= 255
            && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    }

    fn find_brew_location() -> Result<(String, PathBuf)> {
        let configured = std::env::var_os("HOMEBREW_PREFIX")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        let brew = configured
            .as_ref()
            .map(|path| path.join("bin/brew"))
            .filter(|path| path.is_file())
            .or_else(|| platform::which("brew"))
            .or_else(|| {
                ["/opt/homebrew", "/usr/local"]
                    .iter()
                    .map(|prefix| Path::new(prefix).join("bin/brew"))
                    .find(|path| path.is_file())
            })
            .ok_or_else(|| AiupError::PlatformUnsupported("Homebrew is unavailable.".into()))?;
        let resolved = brew.canonicalize().unwrap_or_else(|_| brew.clone());
        let real_prefix = resolved.parent().and_then(Path::parent).unwrap_or(Path::new("."));
        let prefix = configured.unwrap_or_else(|| {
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

    fn expand_home_path(raw: &str, home: &Path) -> PathBuf {
        if raw == "~" {
            home.to_path_buf()
        } else if let Some(rest) = raw.strip_prefix("~/") {
            home.join(rest)
        } else {
            PathBuf::from(raw)
        }
    }

    fn resolve_cask_appdir(home: &Path) -> Option<PathBuf> {
        let raw = match std::env::var("HOMEBREW_CASK_OPTS") {
            Ok(val) if !val.trim().is_empty() => val,
            Ok(_) | Err(std::env::VarError::NotPresent) => return Some(PathBuf::from("/Applications")),
            Err(std::env::VarError::NotUnicode(_)) => return None,
        };
        if raw.contains("--appdir") && raw.chars().any(|ch| matches!(ch, '"' | '\'' | '\\')) {
            return None;
        }
        let mut appdir: Option<String> = None;
        let mut iter = raw.split_whitespace();
        while let Some(part) = iter.next() {
            if let Some(val) = part.strip_prefix("--appdir=") {
                if val.is_empty() {
                    return None;
                }
                appdir = Some(val.to_owned());
            } else if part == "--appdir" {
                let val = iter.next()?;
                if val.is_empty() || val.starts_with('-') {
                    return None;
                }
                appdir = Some(val.to_owned());
            }
        }
        match appdir {
            Some(dir) => {
                let path = expand_home_path(&dir, home);
                if !path.is_absolute()
                    || path.components().any(|part| matches!(part, Component::ParentDir))
                    || path.to_string_lossy().chars().any(char::is_control)
                {
                    return None;
                }
                Some(path)
            }
            None => Some(PathBuf::from("/Applications")),
        }
    }

    fn resolve_app_destination(
        source: &str,
        target: Option<&str>,
        appdir: &Path,
        home: &Path,
    ) -> Option<PathBuf> {
        let dest = if let Some(target) = target {
            if target.is_empty() || target.contains("#{") || target.chars().any(char::is_control) {
                return None;
            }
            let expanded = expand_home_path(target, home);
            if expanded.is_absolute() {
                expanded
            } else {
                appdir.join(expanded)
            }
        } else {
            if source.is_empty() || source.contains("#{") || source.chars().any(char::is_control) {
                return None;
            }
            let name = Path::new(source).file_name()?;
            appdir.join(name)
        };
        valid_app_path(&dest).then_some(dest)
    }

    fn normalize_cask_name(name: &str) -> &str {
        const OFFICIAL_PREFIX: &str = "homebrew/cask/";
        if name.len() > OFFICIAL_PREFIX.len()
            && name.is_char_boundary(OFFICIAL_PREFIX.len())
            && name[..OFFICIAL_PREFIX.len()].eq_ignore_ascii_case(OFFICIAL_PREFIX)
        {
            &name[OFFICIAL_PREFIX.len()..]
        } else {
            name
        }
    }

    fn normalized_app_path(path: &Path) -> PathBuf {
        match (path.parent(), path.file_name()) {
            (Some(parent), Some(name)) => parent
                .canonicalize()
                .map(|resolved| resolved.join(name))
                .unwrap_or_else(|_| path.to_path_buf()),
            _ => path.to_path_buf(),
        }
    }

    fn json_binary_is_app_bundled(value: &Value) -> bool {
        let Some(args) = value.as_array() else {
            return false;
        };
        if args.is_empty() {
            return false;
        }
        if args.iter().all(Value::is_array) {
            return args.iter().all(json_binary_is_app_bundled);
        }
        args.first()
            .and_then(Value::as_str)
            .is_some_and(|src| src.to_ascii_lowercase().contains(".app/"))
    }

    fn parse_json_cask_destinations(
        data: &Value,
        expected_token: &str,
        appdir: &Path,
        home: &Path,
    ) -> Option<Vec<PathBuf>> {
        if let Some(tok) = data.get("token").and_then(Value::as_str) {
            if !tok.eq_ignore_ascii_case(expected_token) {
                return None;
            }
        }
        let artifacts = data.get("artifacts")?.as_array()?;
        let mut destinations = Vec::new();
        for artifact in artifacts {
            let obj = artifact.as_object()?;
            if obj.len() != 1 {
                return None;
            }
            for (kind, value) in obj {
                match kind.as_str() {
                    "app" => {
                        let args = value.as_array()?;
                        if args.is_empty() || args.len() > 2 {
                            return None;
                        }
                        let source = args[0].as_str()?;
                        let target = match args.get(1) {
                            None => None,
                            Some(opts) => {
                                let opts_obj = opts.as_object()?;
                                if opts_obj.len() != 1 {
                                    return None;
                                }
                                let target = opts_obj.get("target")?.as_str()?;
                                Some(target)
                            }
                        };
                        destinations.push(resolve_app_destination(source, target, appdir, home)?);
                    }
                    "binary" => {
                        if !json_binary_is_app_bundled(value) {
                            return None;
                        }
                    }
                    "uninstall" => {
                        if value.as_array().is_some_and(|entries| {
                            entries.iter().any(|entry| {
                                entry.get("pkgutil").is_some_and(|v| !v.is_null())
                                    || entry.get("kext").is_some_and(|v| !v.is_null())
                            })
                        }) {
                            return None;
                        }
                    }
                    "zap" | "caveats" | "bash_completion" | "zsh_completion" | "fish_completion"
                    | "manpage" | "preflight" | "postflight" => {}
                    _ => return None,
                }
            }
        }
        destinations.sort();
        destinations.dedup();
        (!destinations.is_empty()).then_some(destinations)
    }

    fn quoted_ruby_literal(argument: &str) -> Option<(&str, &str)> {
        let quote = argument.chars().next()?;
        if !matches!(quote, '"' | '\'') {
            return None;
        }
        let rest = &argument[1..];
        let (value, after) = rest.split_once(quote)?;
        if value.contains('\\') || value.contains("#{") {
            return None;
        }
        Some((value, after))
    }

    fn starts_with_ruby_keyword(line: &str, kw: &str) -> bool {
        let Some(rest) = line.strip_prefix(kw) else {
            return false;
        };
        rest.is_empty() || rest.starts_with(|ch: char| ch.is_ascii_whitespace() || ch == '(')
    }

    fn strip_ruby_quoted_and_comments(line: &str) -> String {
        let mut out = String::with_capacity(line.len());
        let mut quote: Option<char> = None;
        let mut escaped = false;
        for ch in line.chars() {
            if let Some(q) = quote {
                if q == '"' && escaped {
                    escaped = false;
                } else if q == '"' && ch == '\\' {
                    escaped = true;
                } else if ch == q {
                    quote = None;
                }
                continue;
            }
            if ch == '#' {
                break;
            }
            if matches!(ch, '"' | '\'') {
                quote = Some(ch);
                out.push(' ');
                continue;
            }
            out.push(ch);
        }
        out
    }

    fn parse_ruby_app_line(line: &str, appdir: &Path, home: &Path) -> Option<PathBuf> {
        let rest = line.strip_prefix("app")?;
        let (parenthesized, inner) = if let Some(after_open) = rest.strip_prefix('(') {
            (true, after_open.trim_start())
        } else if rest.starts_with(|ch: char| ch.is_ascii_whitespace()) {
            (false, rest.trim_start())
        } else {
            return None;
        };
        let (source, remainder) = quoted_ruby_literal(inner)?;
        let remainder = remainder.trim_start();
        let (target, after_args) = if let Some(after_comma) = remainder.strip_prefix(',') {
            let after_target = after_comma.trim_start().strip_prefix("target:")?;
            let (value, after_val) = quoted_ruby_literal(after_target.trim_start())?;
            (Some(value), after_val.trim_start())
        } else {
            (None, remainder)
        };
        let trailing = if parenthesized {
            after_args.strip_prefix(')')?.trim_start()
        } else {
            after_args
        };
        if !trailing.is_empty() && !trailing.starts_with('#') {
            return None;
        }
        resolve_app_destination(source, target, appdir, home)
    }

    fn parse_ruby_cask_tap(body: &str) -> std::result::Result<Option<String>, ()> {
        let mut tap: Option<String> = None;
        for line in body.lines().map(str::trim) {
            if let Some(comment) = line.strip_prefix("# tap: ") {
                let value = comment.trim();
                if value.is_empty() || !valid_brew_token(value) {
                    return Err(());
                }
                if let Some(prev) = &tap {
                    if !prev.eq_ignore_ascii_case(value) {
                        return Err(());
                    }
                } else {
                    tap = Some(value.to_owned());
                }
            }
        }
        Ok(tap)
    }

    fn ruby_code_before_comment(line: &str) -> &str {
        let mut quote: Option<char> = None;
        let mut escaped = false;
        for (idx, ch) in line.char_indices() {
            if let Some(q) = quote {
                if q == '"' && escaped {
                    escaped = false;
                } else if q == '"' && ch == '\\' {
                    escaped = true;
                } else if ch == q {
                    quote = None;
                }
                continue;
            }
            if ch == '#' {
                return &line[..idx];
            }
            if matches!(ch, '"' | '\'') {
                quote = Some(ch);
            }
        }
        line
    }

    fn parse_ruby_cask_destinations(
        body: &str,
        expected_token: &str,
        appdir: &Path,
        home: &Path,
    ) -> Option<Vec<PathBuf>> {
        const DISALLOWED_ARTIFACTS: &[&str] = &[
            "suite",
            "pkg",
            "installer",
            "artifact",
            "stage_only",
            "prefpane",
            "qlplugin",
            "mdimporter",
            "dictionary",
            "colorpicker",
            "service",
            "screen_saver",
            "input_method",
            "internet_plugin",
            "audio_unit_plugin",
            "vst_plugin",
            "vst3_plugin",
            "keyboard_layout",
            "font",
        ];
        let mut destinations = Vec::new();
        for line in body.lines().map(str::trim) {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let code = ruby_code_before_comment(line);
            if starts_with_ruby_keyword(line, "cask") {
                let rest = line.strip_prefix("cask").unwrap_or_default().trim_start();
                let inner = rest.strip_prefix('(').unwrap_or(rest).trim_start();
                if let Some((tok, _)) = quoted_ruby_literal(inner) {
                    if !tok.eq_ignore_ascii_case(expected_token) {
                        return None;
                    }
                }
                if !code.contains(';') {
                    continue;
                }
            }
            if starts_with_ruby_keyword(line, "app") {
                destinations.push(parse_ruby_app_line(line, appdir, home)?);
                continue;
            }
            let stripped = strip_ruby_quoted_and_comments(line);
            for segment in stripped.split([';', '{', '}']).map(str::trim) {
                if segment.is_empty() {
                    continue;
                }
                if starts_with_ruby_keyword(segment, "app")
                    || DISALLOWED_ARTIFACTS
                        .iter()
                        .any(|kw| starts_with_ruby_keyword(segment, kw))
                {
                    return None;
                }
                if starts_with_ruby_keyword(segment, "binary")
                    && !code.to_ascii_lowercase().contains(".app/")
                {
                    return None;
                }
                if segment.contains("pkgutil:") || segment.contains("kext:")
                    || segment.contains(":pkgutil") || segment.contains(":kext")
                {
                    return None;
                }
            }
        }
        destinations.sort();
        destinations.dedup();
        (!destinations.is_empty()).then_some(destinations)
    }

    fn dir_children(path: &Path) -> io::Result<Vec<(String, PathBuf)>> {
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

    fn read_installed_casks(
        prefix: &Path,
        home: &Path,
        appdir: Option<&Path>,
    ) -> Result<Vec<InstalledCask>> {
        let caskroom = prefix.join("Caskroom");
        let racks = match dir_children(&caskroom) {
            Ok(racks) => racks,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err.into()),
        };
        let mut casks = Vec::new();
        for (token, rack) in racks {
            if !valid_brew_token(&token) {
                continue;
            }
            let metadata = rack.join(".metadata");
            let versions = match dir_children(&metadata) {
                Ok(versions) => versions,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err.into()),
            };
            let Some((_, receipt_dir)) = versions
                .into_iter()
                .max_by(|left, right| version_cmp(&left.0, &right.0))
            else {
                continue;
            };
            let mut receipt_tap: Option<String> = None;
            let mut metadata_invalid = false;
            match prefs::read_bounded(&metadata.join("INSTALL_RECEIPT.json")) {
                Ok(Some(bytes)) => match serde_json::from_slice::<Value>(&bytes) {
                    Ok(receipt) => {
                        if let Some(found) = receipt["source"]["tap"]
                            .as_str()
                            .or_else(|| receipt["tap"].as_str())
                            .filter(|v| !v.is_empty())
                        {
                            if valid_brew_token(found) {
                                receipt_tap = Some(found.to_owned());
                            } else {
                                metadata_invalid = true;
                            }
                        }
                    }
                    Err(_) => metadata_invalid = true,
                },
                Ok(None) => {}
                Err(_) => metadata_invalid = true,
            }
            let mut cask_tap: Option<String> = None;
            let mut destinations = None;
            if let Ok(timestamps) = dir_children(&receipt_dir) {
                for (_, timestamp) in timestamps.into_iter().rev() {
                    let receipts = timestamp.join("Casks");
                    let json_path = receipts.join(format!("{token}.json"));
                    let rb_path = receipts.join(format!("{token}.rb"));
                    let has_json = !matches!(
                        fs::symlink_metadata(&json_path),
                        Err(err) if err.kind() == io::ErrorKind::NotFound
                    );
                    let has_rb = !matches!(
                        fs::symlink_metadata(&rb_path),
                        Err(err) if err.kind() == io::ErrorKind::NotFound
                    );
                    if !has_json && !has_rb {
                        continue;
                    }
                    if has_json && has_rb {
                        // Mixed JSON and Ruby receipts in the same install timestamp: fail closed.
                        metadata_invalid = true;
                        break;
                    }
                    if has_json {
                        match prefs::read_bounded(&json_path) {
                            Ok(Some(bytes)) => match serde_json::from_slice::<Value>(&bytes) {
                                Ok(data) => {
                                    if let Some(found) =
                                        data["tap"].as_str().filter(|v| !v.is_empty())
                                    {
                                        if valid_brew_token(found) {
                                            cask_tap = Some(found.to_owned());
                                        } else {
                                            metadata_invalid = true;
                                        }
                                    }
                                    if !metadata_invalid {
                                        if let Some(appdir) = appdir {
                                            destinations = parse_json_cask_destinations(
                                                &data, &token, appdir, home,
                                            );
                                        }
                                    }
                                }
                                Err(_) => metadata_invalid = true,
                            },
                            _ => metadata_invalid = true,
                        }
                        break;
                    }
                    if has_rb {
                        match prefs::read_bounded(&rb_path) {
                            Ok(Some(bytes)) => match std::str::from_utf8(&bytes) {
                                Ok(body) => {
                                    match parse_ruby_cask_tap(body) {
                                        Ok(found) => cask_tap = found,
                                        Err(()) => metadata_invalid = true,
                                    }
                                    if !metadata_invalid {
                                        if let Some(appdir) = appdir {
                                            destinations = parse_ruby_cask_destinations(
                                                body, &token, appdir, home,
                                            );
                                        }
                                    }
                                }
                                Err(_) => metadata_invalid = true,
                            },
                            _ => metadata_invalid = true,
                        }
                        break;
                    }
                }
            }
            fn norm_tap(t: &str) -> &str {
                if t.is_empty() || t.eq_ignore_ascii_case("homebrew/cask") {
                    ""
                } else {
                    t
                }
            }
            if let (Some(rt), Some(ct)) = (receipt_tap.as_deref(), cask_tap.as_deref()) {
                if !norm_tap(rt).eq_ignore_ascii_case(norm_tap(ct)) {
                    metadata_invalid = true;
                }
            }
            if metadata_invalid {
                destinations = None;
            }
            let tap = cask_tap.or(receipt_tap).unwrap_or_default();
            let full_name = if tap.is_empty() || tap.eq_ignore_ascii_case("homebrew/cask") {
                token.clone()
            } else {
                format!("{tap}/{token}")
            };
            casks.push(InstalledCask {
                full_name,
                destinations,
            });
        }
        Ok(casks)
    }

    pub(super) async fn observe_macos_casks(ctx: &EngineContext) -> Result<()> {
        let Some(provider) = ctx.registry.get("brew-cask") else { return Ok(()) };
        if !provider.is_available(&ctx.provider_ctx).await { return Ok(()); }
        let records = provider.extras(&ctx.provider_ctx).await?;
        let observed_file = ctx.paths.observed_bundles_file();
        let initial = observed_casks(ctx)?;
        let home = Paths::home_dir()?;

        let updated = tokio::task::spawn_blocking(move || -> Result<Option<BTreeMap<String, ObservedBundle>>> {
            let mut observed = initial.clone();
            let caskroom = find_brew_location().ok().and_then(|(_, prefix)| {
                let appdir = resolve_cask_appdir(&home);
                read_installed_casks(&prefix, &home, appdir.as_deref()).ok()
            });

            let mut installed_keys = HashSet::new();
            let mut receipt_paths: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
            for record in &records {
                installed_keys.insert(normalize_cask_name(&record.name).to_ascii_lowercase());
            }
            if let Some(casks) = caskroom {
                for cask in casks {
                    let key = normalize_cask_name(&cask.full_name).to_ascii_lowercase();
                    installed_keys.insert(key.clone());
                    if let Some(dests) = cask.destinations {
                        receipt_paths.entry(key).or_default().extend(dests);
                    }
                }
            }

            // Prune casks that are no longer installed in Caskroom while retaining
            // previously observed records for installed casks whose app was removed.
            observed.retain(|key, _| {
                installed_keys.contains(&normalize_cask_name(key).to_ascii_lowercase())
            });

            for record in records {
                let canonical_name = normalize_cask_name(&record.name);
                if !valid_brew_token(canonical_name) {
                    continue;
                }
                let mut paths_to_check = Vec::new();
                if let Some(path) = record.path {
                    paths_to_check.push(path);
                }
                if let Some(extra) = receipt_paths.get(&canonical_name.to_ascii_lowercase()) {
                    paths_to_check.extend(extra.iter().cloned());
                }
                paths_to_check.sort();
                paths_to_check.dedup();
                for path in paths_to_check {
                    if !valid_app_path(&path)
                        || !fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir())
                    {
                        continue;
                    }
                    let Some(id) = read_app_info(&path)
                        .ok()
                        .and_then(|info| info.bundle_id)
                        .filter(|id| safe_bundle_id(id))
                    else {
                        continue;
                    };
                    let entry = observed.entry(canonical_name.to_owned()).or_default();
                    if !entry.paths.contains(&path) {
                        entry.paths.push(path);
                    }
                    if !entry.bundle_ids.contains(&id) {
                        entry.bundle_ids.push(id);
                    }
                }
            }

            normalize_observed(&mut observed);
            if observed == initial {
                Ok(None)
            } else {
                Ok(Some(observed))
            }
        })
        .await
        .map_err(|err| AiupError::Other(format!("Could not update observed casks. {err}")))??;

        if let Some(mut observed) = updated {
            write_bounded_observed(&observed_file, &mut observed)?;
        }
        Ok(())
    }

    async fn scan_app_bundles(home: PathBuf) -> Result<AppScan> {
        tokio::task::spawn_blocking(move || {
            let mut by_bundle_id: BTreeMap<String, BTreeSet<PathBuf>> = BTreeMap::new();
            let roots = [
                PathBuf::from("/Applications"),
                home.join("Applications"),
                home.join("Desktop"),
                home.join("Downloads"),
            ];
            for root in roots {
                match fs::symlink_metadata(&root) {
                    Ok(meta) if meta.is_dir() => {}
                    Ok(_) => continue,
                    Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                    Err(err) => {
                        return Err(AiupError::Other(format!(
                            "Could not finish the app location scan. {err}"
                        )));
                    }
                }
                for entry in WalkDir::new(&root)
                    .follow_links(false)
                    .max_depth(3)
                    .into_iter()
                    .filter_entry(|entry| {
                        !entry.path().ancestors().skip(1).any(is_app_path)
                    })
                {
                    let entry = entry.map_err(|err| {
                        AiupError::Other(format!("Could not finish the app location scan. {err}"))
                    })?;
                    if entry.file_type().is_dir() && is_app_path(entry.path()) {
                        match read_app_info(entry.path()) {
                            Ok(info) => {
                                if let Some(id) = info.bundle_id.filter(|id| safe_bundle_id(id)) {
                                    by_bundle_id.entry(id).or_default().insert(entry.into_path());
                                }
                            }
                            Err(AiupError::Io(err))
                                if err.kind() == io::ErrorKind::PermissionDenied =>
                            {
                                return Err(AiupError::Other(format!(
                                    "Could not finish the app location scan. {err}"
                                )));
                            }
                            Err(_) => {}
                        }
                    }
                }
            }

            let mut running_app_paths = Vec::new();
            let mut running_bundle_ids = BTreeSet::new();
            for running in platform::running_app_paths() {
                let canonical = running.canonicalize().unwrap_or_else(|_| running.clone());
                if let Some(bundle) = canonical.ancestors().find(|path| is_app_path(path)) {
                    if let Ok(info) = read_app_info(bundle) {
                        if let Some(id) = info.bundle_id.filter(|id| safe_bundle_id(id)) {
                            running_bundle_ids.insert(id);
                        }
                    }
                }
                running_app_paths.push(canonical);
            }

            Ok(AppScan {
                by_bundle_id,
                running_app_paths,
                running_bundle_ids,
            })
        })
        .await
        .map_err(|err| AiupError::Other(format!("Could not finish the app location scan. {err}")))?
    }

    async fn spotlight_apps_for_bundle_id<'a>(
        id: &str,
        cache: &'a mut BTreeMap<String, BTreeSet<PathBuf>>,
    ) -> Result<&'a BTreeSet<PathBuf>> {
        if !safe_bundle_id(id) {
            return Err(AiupError::Usage("Invalid macOS bundle identifier".into()));
        }
        if !cache.contains_key(id) {
            let query = format!("kMDItemCFBundleIdentifier == '{id}'");
            let output = run_read("/usr/bin/mdfind", &[&query], 10, MDFIND_MAX_BYTES).await?;
            if output.exit_code != 0 || output.timed_out || output.stdout.len() >= MDFIND_MAX_BYTES {
                return Err(AiupError::Other(
                    "Spotlight could not complete the bundle location check.".into(),
                ));
            }
            let apps: BTreeSet<PathBuf> = output
                .stdout
                .lines()
                .map(PathBuf::from)
                .filter(|path| path.is_dir() && is_app_path(path))
                .collect();
            cache.insert(id.to_owned(), apps);
        }
        Ok(&cache[id])
    }

    fn cask_policy_reason(ctx: &EngineContext, cask: &InstalledCask) -> Option<String> {
        let candidates = [
            format!("bc:{}", cask.full_name),
            format!("pkg:brew-cask:{}", cask.full_name),
        ];
        for id in &candidates {
            if let Some(reason) = ctx.prefs.policy_reason(id) {
                return Some(reason);
            }
        }
        for entry in ctx.catalog.all_for_platform(PlatformKind::MacOs) {
            if entry.kind != "brew-cask" {
                continue;
            }
            let pkg = if entry.macos_package.is_empty() { &entry.id } else { &entry.macos_package };
            if prefs::policy_ids_match(&format!("bc:{pkg}"), &candidates[0]) {
                if let Some(reason) = ctx.prefs.policy_reason(&entry.id) {
                    return Some(reason);
                }
            }
        }
        None
    }

    fn destinations_confirmed_missing(destinations: &[PathBuf]) -> bool {
        if destinations.is_empty() {
            return false;
        }
        for path in destinations {
            if !valid_app_path(path) {
                return false;
            }
            // A missing app directory may mean an external volume is offline.
            if !path.parent().is_some_and(|parent| {
                fs::symlink_metadata(parent).is_ok_and(|meta| meta.is_dir())
            }) {
                return false;
            }
            // Use symlink_metadata so present apps, regular files, broken symlinks,
            // and inaccessible paths all fail closed and are never treated as missing.
            if !matches!(fs::symlink_metadata(path), Err(err) if err.kind() == io::ErrorKind::NotFound) {
                return false;
            }
        }
        true
    }

    fn lookup_observed<'a>(
        observed: &'a BTreeMap<String, ObservedBundle>,
        cask: &InstalledCask,
    ) -> Option<&'a ObservedBundle> {
        observed.get(&cask.full_name).or_else(|| {
            observed
                .iter()
                .find(|(key, _)| normalize_cask_name(key).eq_ignore_ascii_case(&cask.full_name))
                .map(|(_, value)| value)
        })
    }

    pub(super) async fn run_macos_cleanup(
        ctx: &EngineContext,
        target: &str,
        apply: bool,
    ) -> Result<String> {
        if target == "homebrew" || target.starts_with("bc:") {
            run_macos_homebrew_cleanup(ctx, target, apply).await
        } else if let Some(id) = target.strip_prefix("di:app:") {
            run_macos_detected_app_cleanup(ctx, target, id, apply).await
        } else {
            Err(AiupError::Usage(
                "Use aiup cleanup homebrew, bc:<name>, or di:app:<bundle-id>".into(),
            ))
        }
    }

    async fn run_macos_homebrew_cleanup(
        ctx: &EngineContext,
        target: &str,
        apply: bool,
    ) -> Result<String> {
        if target == "homebrew" && apply {
            return Err(AiupError::Usage(
                "Bulk apply is not supported for Homebrew cleanup. Preview with aiup cleanup homebrew, then run aiup cleanup bc:<name> --apply for one app.".into(),
            ));
        }
        let selected = if target == "homebrew" {
            None
        } else {
            let name = target.strip_prefix("bc:").unwrap_or_default();
            if !valid_brew_token(name) {
                return Err(AiupError::Usage("Invalid Homebrew cask name".into()));
            }
            Some(normalize_cask_name(name))
        };

        let (brew_program, prefix) = find_brew_location()?;
        let home = Paths::home_dir()?;
        let Some(appdir) = resolve_cask_appdir(&home) else {
            if selected.is_some() {
                return Err(AiupError::Other(
                    "Could not safely parse HOMEBREW_CASK_OPTS --appdir.".into(),
                ));
            }
            return Ok("No confirmed cleanup candidates.\n".into());
        };

        // Read fresh Caskroom metadata directly from disk so we never act on stale state.
        let installed = {
            let prefix = prefix.clone();
            let home = home.clone();
            let appdir = appdir.clone();
            tokio::task::spawn_blocking(move || read_installed_casks(&prefix, &home, Some(&appdir)))
                .await
                .map_err(|err| AiupError::Other(format!("Could not read Homebrew Caskroom. {err}")))??
        };
        let observed = observed_casks(ctx)?;

        let matched_casks: Vec<&InstalledCask> = if let Some(selected) = selected {
            let exact: Vec<&InstalledCask> = installed
                .iter()
                .filter(|cask| cask.full_name.eq_ignore_ascii_case(selected))
                .collect();
            if exact.len() > 1 {
                return Err(AiupError::Usage(
                    "Ambiguous Homebrew cask name. Use the full tap/name.".into(),
                ));
            }
            exact
        } else {
            installed.iter().collect()
        };

        let mut preliminary: Vec<(&InstalledCask, Vec<PathBuf>, &[String])> = Vec::new();
        for cask in matched_casks {
            if let Some(reason) = cask_policy_reason(ctx, cask) {
                if selected.is_some() {
                    return Err(AiupError::Usage(reason));
                }
                continue;
            }
            let Some(receipt_dests) = cask.destinations.as_ref() else {
                continue;
            };
            let Some(obs) = lookup_observed(&observed, cask) else {
                continue;
            };
            if obs.paths.is_empty()
                || obs.bundle_ids.is_empty()
                || obs.paths.iter().any(|path| !valid_app_path(path))
                || obs.bundle_ids.iter().any(|id| !safe_bundle_id(id))
            {
                continue;
            }
            let observed_paths: HashSet<PathBuf> = obs
                .paths
                .iter()
                .map(|path| normalized_app_path(path))
                .collect();
            let all_observed = !receipt_dests.is_empty()
                && receipt_dests
                    .iter()
                    .all(|dest| observed_paths.contains(&normalized_app_path(dest)));
            if !all_observed {
                continue;
            }
            let mut destinations = receipt_dests.clone();
            destinations.extend(obs.paths.iter().cloned());
            destinations.sort();
            destinations.dedup();
            if !destinations_confirmed_missing(&destinations) {
                continue;
            }
            preliminary.push((cask, destinations, obs.bundle_ids.as_slice()));
        }

        if preliminary.is_empty() {
            return Ok("No confirmed cleanup candidates.\n".into());
        }

        let scan = scan_app_bundles(home).await?;
        let mut spotlight_cache: BTreeMap<String, BTreeSet<PathBuf>> = BTreeMap::new();
        let mut confirmed: Vec<(&InstalledCask, Vec<PathBuf>)> = Vec::new();

        // Check all observed bundle IDs as one unit per cask: finding any copy
        // of any bundle ID disqualifies cleanup for the entire cask.
        for (cask, destinations, bundle_ids) in preliminary {
            let mut found_anywhere = false;
            for id in bundle_ids {
                if scan.running_bundle_ids.contains(id)
                    || scan.by_bundle_id.get(id).is_some_and(|apps| !apps.is_empty())
                {
                    found_anywhere = true;
                    break;
                }
                if !spotlight_apps_for_bundle_id(id, &mut spotlight_cache).await?.is_empty() {
                    found_anywhere = true;
                    break;
                }
            }
            if !found_anywhere {
                confirmed.push((cask, destinations));
            }
        }

        if confirmed.is_empty() {
            return Ok("No confirmed cleanup candidates.\n".into());
        }

        let apply = apply && !ctx.provider_ctx.dry_run;
        if !apply {
            let mut lines = Vec::with_capacity(confirmed.len());
            for (cask, destinations) in confirmed {
                let missing = destinations
                    .iter()
                    .map(|path| sanitize_and_redact(&path.display().to_string()))
                    .collect::<Vec<_>>()
                    .join(", ");
                let name = sanitize_and_redact(&cask.full_name);
                lines.push(format!(
                    "bc:{name}: missing {missing} (preview; run aiup cleanup bc:{name} --apply to finish Homebrew uninstall)"
                ));
            }
            return Ok(lines.join("\n") + "\n");
        }

        if confirmed.len() != 1 {
            return Err(AiupError::Usage(
                "Homebrew cleanup apply requires a single unambiguous bc:<name> target.".into(),
            ));
        }
        let (cask, destinations) = confirmed.into_iter().next().expect("one cask");

        // Fresh immediate re-check before invoking Homebrew's forced cask uninstall.
        if let Some(reason) = cask_policy_reason(ctx, cask) {
            return Err(AiupError::Usage(reason));
        }
        if !destinations_confirmed_missing(&destinations) {
            return Err(AiupError::Other(
                "App destination state changed before Homebrew uninstall could start.".into(),
            ));
        }

        let started = Instant::now();
        let tool = format!("bc:{}", cask.full_name);
        let args = vec![
            "uninstall".to_owned(),
            "--cask".to_owned(),
            "--force".to_owned(),
            cask.full_name.clone(),
        ];
        let options = RunOptions {
            env: vec![
                ("HOMEBREW_NO_AUTO_UPDATE".into(), "1".into()),
                ("HOMEBREW_NO_ENV_HINTS".into(), "1".into()),
            ],
            timeout_secs: 600,
            max_bytes: 1024 * 1024,
            detach_tty: true,
            detect_prompts: false,
            ..RunOptions::default()
        };
        let mut log = history::RunLog::open(&ctx.paths).ok();
        let exec_result = run_command(&brew_program, &args, &options, None).await;
        ctx.provider_ctx.invalidate_provider("brew-cask").await;
        crate::detect::invalidate_cache(&ctx.paths);

        let duration = started.elapsed().as_secs();
        let (ok, note, error) = match exec_result {
            Ok(output) => {
                if let Some(log) = &mut log {
                    for line in output.combined.lines() {
                        let _ = log.line(&tool, &sanitize_and_redact(line));
                    }
                }
                if output.timed_out {
                    (
                        false,
                        "Homebrew cask uninstall timed out.".to_owned(),
                        Some(AiupError::Timeout(format!(
                            "Homebrew uninstall for {} timed out.",
                            sanitize_and_redact(&cask.full_name)
                        ))),
                    )
                } else if output.exit_code != 0 {
                    let msg = format!(
                        "Homebrew uninstall exited with status {}.",
                        output.exit_code
                    );
                    (
                        false,
                        msg.clone(),
                        Some(AiupError::Other(format!(
                            "Homebrew uninstall for {} failed. {msg}",
                            sanitize_and_redact(&cask.full_name)
                        ))),
                    )
                } else {
                    (true, "Finished Homebrew cask uninstall.".to_owned(), None)
                }
            }
            Err(err) => {
                let note = sanitize_and_redact(&err.to_string());
                if let Some(log) = &mut log {
                    let _ = log.line(&tool, &note);
                }
                (false, note, Some(err))
            }
        };

        let row = ToolResult {
            tool: tool.clone(),
            channel: "brew-cask".into(),
            result: if ok { "cleaned" } else { "failed" }.into(),
            note: note.clone(),
            duration,
            ..ToolResult::default()
        };
        if let Some(mut log) = log {
            let _ = log.line(&tool, &note);
            let rows = vec![row];
            let report = RunReport {
                mode: "cleanup".into(),
                schema: report::RUN_SCHEMA.into(),
                platform: ctx.provider_ctx.platform.to_string(),
                duration,
                counts: report::tally(rows.iter().map(|row| row.result.as_str())),
                log: Some(log.path.display().to_string()),
                tools: rows,
                exit_code: i32::from(!ok),
                ..RunReport::default()
            };
            let _ = log.finish(ctx, &report);
        }

        if let Some(err) = error {
            return Err(err);
        }

        if let Ok(mut saved) = observed_casks(ctx) {
            let before = saved.len();
            saved.retain(|key, _| !normalize_cask_name(key).eq_ignore_ascii_case(&cask.full_name));
            if saved.len() != before {
                let _ = write_bounded_observed(&ctx.paths.observed_bundles_file(), &mut saved);
            }
        }

        Ok(format!(
            "bc:{}: finished Homebrew uninstall.\n",
            sanitize_and_redact(&cask.full_name)
        ))
    }

    async fn run_macos_detected_app_cleanup(
        ctx: &EngineContext,
        target: &str,
        id: &str,
        apply: bool,
    ) -> Result<String> {
        if !safe_bundle_id(id) {
            return Err(AiupError::Usage("Invalid macOS bundle identifier".into()));
        }
        if let Some(reason) = ctx.prefs.policy_reason(target) {
            return Err(AiupError::Usage(reason));
        }
        let home = Paths::home_dir()?;
        let scan = scan_app_bundles(home.clone()).await?;
        let mut spotlight_cache: BTreeMap<String, BTreeSet<PathBuf>> = BTreeMap::new();

        let mut raw_apps = spotlight_apps_for_bundle_id(id, &mut spotlight_cache).await?.clone();
        if let Some(scanned) = scan.by_bundle_id.get(id) {
            raw_apps.extend(scanned.iter().cloned());
        }
        let mut canonical_to_app: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
        for app in raw_apps {
            let key = app.canonicalize().unwrap_or_else(|_| app.clone());
            canonical_to_app.entry(key).or_insert(app);
        }
        if canonical_to_app.len() != 1 {
            return Ok("No confirmed cleanup candidates.\n".into());
        }
        let (canonical_app, app) = canonical_to_app.into_iter().next().expect("one app");
        let allowed_roots = [PathBuf::from("/Applications"), home.join("Applications")];
        let allowed = allowed_roots.iter().any(|root| {
            let canonical_root = root.canonicalize().unwrap_or_else(|_| root.clone());
            app.starts_with(root) && canonical_app.starts_with(&canonical_root)
        });
        if !allowed
            || !fs::symlink_metadata(&app).is_ok_and(|meta| meta.is_dir())
            || !read_app_info(&app).is_ok_and(|info| info.bundle_id.as_deref() == Some(id))
            || scan.running_bundle_ids.contains(id)
            || scan.running_app_paths.iter().any(|path| path.starts_with(&canonical_app))
        {
            return Ok("No confirmed cleanup candidates.\n".into());
        }

        let inventory = crate::detect::collect_inventory(
            &ctx.provider_ctx,
            &ctx.catalog,
            &ctx.registry,
            true,
        )
        .await?;
        if !inventory.items.iter().any(|item| {
            item.kind == "detected"
                && !item.managed
                && item
                    .path
                    .as_deref()
                    .and_then(|path| path.canonicalize().ok())
                    .is_some_and(|path| path == canonical_app)
        }) {
            return Err(AiupError::Usage(
                "Use the original package manager to remove this app".into(),
            ));
        }

        let mut candidates = BTreeSet::new();
        candidates.insert(app.clone());
        let canonical_home = home.canonicalize().unwrap_or_else(|_| home.clone());
        for (subdir, leaf) in [
            ("Application Support", id.to_owned()),
            ("Caches", id.to_owned()),
            ("Logs", id.to_owned()),
            ("Preferences", format!("{id}.plist")),
            ("Saved Application State", format!("{id}.savedState")),
            ("Containers", id.to_owned()),
        ] {
            let parent = home.join("Library").join(subdir);
            let expected_parent = canonical_home.join("Library").join(subdir);
            let path = parent.join(leaf);
            if parent.canonicalize().is_ok_and(|resolved| resolved == expected_parent)
                && fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file() || meta.is_dir())
            {
                candidates.insert(path);
            }
        }

        if candidates.is_empty() {
            return Ok("No confirmed cleanup candidates.\n".into());
        }

        let apply = apply && !ctx.provider_ctx.dry_run;
        if apply {
            let still_running = platform::running_app_paths().into_iter().any(|path| {
                let canonical = path.canonicalize().unwrap_or(path);
                canonical.starts_with(&canonical_app)
            });
            if still_running
                || !fs::symlink_metadata(&app).is_ok_and(|meta| meta.is_dir())
                || !read_app_info(&app).is_ok_and(|info| info.bundle_id.as_deref() == Some(id))
            {
                return Err(AiupError::Other(
                    "App state changed before cleanup could start.".into(),
                ));
            }
        }

        let started = Instant::now();
        let mut lines = Vec::new();
        let mut log = if apply { history::RunLog::open(&ctx.paths).ok() } else { None };
        let mut rows = Vec::new();
        let mut failure = None;
        for path in candidates {
            if apply {
                match platform::move_to_trash(&path) {
                    Ok(()) => {
                        let line = format!(
                            "{target}: moved {} to Trash.",
                            sanitize_and_redact(&path.display().to_string())
                        );
                        if let Some(log) = &mut log {
                            let _ = log.line(target, &line);
                        }
                        lines.push(line);
                        rows.push(ToolResult {
                            tool: target.to_owned(),
                            result: "cleaned".into(),
                            note: "Moved one confirmed item to Trash.".into(),
                            ..ToolResult::default()
                        });
                    }
                    Err(err) => {
                        let note = sanitize_and_redact(&err.to_string());
                        if let Some(log) = &mut log {
                            let _ = log.line(target, &note);
                        }
                        rows.push(ToolResult {
                            tool: target.to_owned(),
                            result: "failed".into(),
                            note,
                            ..ToolResult::default()
                        });
                        failure = Some(err);
                        break;
                    }
                }
            } else {
                lines.push(format!(
                    "{target}: {}",
                    sanitize_and_redact(&path.display().to_string())
                ));
            }
        }
        if apply {
            crate::detect::invalidate_cache(&ctx.paths);
        }
        if let Some(mut log) = log {
            let report = RunReport {
                mode: "cleanup".into(),
                schema: report::RUN_SCHEMA.into(),
                platform: ctx.provider_ctx.platform.to_string(),
                duration: started.elapsed().as_secs(),
                counts: report::tally(rows.iter().map(|row| row.result.as_str())),
                log: Some(log.path.display().to_string()),
                tools: rows,
                exit_code: i32::from(failure.is_some()),
                ..RunReport::default()
            };
            let _ = log.finish(ctx, &report);
        }
        if let Some(error) = failure {
            return Err(AiupError::Other(format!(
                "Moved {} items to Trash before cleanup stopped. {error}",
                lines.len()
            )));
        }
        Ok(lines.join("\n") + "\n")
    }
}
