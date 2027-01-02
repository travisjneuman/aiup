//! Platform directory resolution and private atomic filesystem helpers.

use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::error::{AiupError, Result};
use crate::timeutil;

pub const PRIVATE_DIR_MODE: u32 = 0o700;
pub const PRIVATE_FILE_MODE: u32 = 0o600;

#[derive(Debug, Clone)]
pub struct Paths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub state_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub runtime_dir: PathBuf,
    pub logs_dir: PathBuf,
    pub fleet_dir: PathBuf,
    pub runs_dir: PathBuf,
    pub http_cache_dir: PathBuf,
    pub npm_prefix: PathBuf,
    pub local_bin: PathBuf,
}

impl Paths {
    pub fn resolve(cfg: &Config) -> Result<Self> {
        let home = home_dir()?;
        let default_local_bin = default_local_bin(&home);
        let local_bin = cfg
            .local_bin
            .as_deref()
            .map(|p| expand_tilde(p, &home))
            .unwrap_or(default_local_bin);

        if let Some(root_raw) = cfg.state_dir.as_deref() {
            let root = expand_tilde(root_raw, &home);
            return Ok(resolve_under_state_dir(cfg, &home, root, local_bin));
        }

        #[cfg(target_os = "macos")]
        {
            let root = home.join(".local").join("share").join("aiup");
            let cache_dir = root.join("cache");
            let npm_prefix = cfg
                .npm_prefix
                .as_deref()
                .map(|p| expand_tilde(p, &home))
                .unwrap_or_else(|| root.join("npm"));
            Ok(Self {
                config_dir: root.clone(),
                data_dir: root.clone(),
                state_dir: root.clone(),
                logs_dir: root.join("logs"),
                fleet_dir: root.join("fleet"),
                runs_dir: cache_dir.join("runs"),
                http_cache_dir: cache_dir.join("http-etag"),
                runtime_dir: cache_dir.join("runtime"),
                cache_dir,
                npm_prefix,
                local_bin,
            })
        }

        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let config_dir = xdg_dir("XDG_CONFIG_HOME", home.join(".config")).join("aiup");
            let data_dir =
                xdg_dir("XDG_DATA_HOME", home.join(".local").join("share")).join("aiup");
            let state_dir =
                xdg_dir("XDG_STATE_HOME", home.join(".local").join("state")).join("aiup");
            let cache_dir = xdg_dir("XDG_CACHE_HOME", home.join(".cache")).join("aiup");
            let runtime_dir = private_xdg_runtime_dir()
                .map(|d| d.join("aiup"))
                .unwrap_or_else(|| cache_dir.join("run"));
            let npm_prefix = cfg
                .npm_prefix
                .as_deref()
                .map(|p| expand_tilde(p, &home))
                .unwrap_or_else(|| data_dir.join("npm"));
            Ok(Self {
                logs_dir: state_dir.join("logs"),
                fleet_dir: state_dir.join("fleet"),
                runs_dir: state_dir.join("runs"),
                http_cache_dir: cache_dir.join("http-etag"),
                config_dir,
                data_dir,
                state_dir,
                cache_dir,
                runtime_dir,
                npm_prefix,
                local_bin,
            })
        }

        #[cfg(windows)]
        {
            let base = local_appdata(&home).join("aiup");
            let config_dir = base.join("config");
            let data_dir = base.join("data");
            let state_dir = base.join("state");
            let cache_dir = base.join("cache");
            let runtime_dir = cache_dir.join("run");
            let npm_prefix = cfg
                .npm_prefix
                .as_deref()
                .map(|p| expand_tilde(p, &home))
                .unwrap_or_else(|| data_dir.join("npm"));
            Ok(Self {
                logs_dir: state_dir.join("logs"),
                fleet_dir: state_dir.join("fleet"),
                runs_dir: state_dir.join("runs"),
                http_cache_dir: cache_dir.join("http-etag"),
                config_dir,
                data_dir,
                state_dir,
                cache_dir,
                runtime_dir,
                npm_prefix,
                local_bin,
            })
        }
    }

    pub fn preferences_file(&self) -> PathBuf {
        self.config_dir.join("preferences.json")
    }

    pub fn channels_file(&self) -> PathBuf {
        self.config_dir.join("channels.tsv")
    }

    pub fn recipes_file(&self) -> PathBuf {
        self.config_dir.join("recipes.conf")
    }

    pub fn recipes_approved_file(&self) -> PathBuf {
        self.config_dir.join("recipes-approved.json")
    }

    pub fn fleet_hosts_file(&self, cfg: &Config) -> PathBuf {
        if let Some(custom) = cfg.fleet_file.as_deref() {
            if let Ok(home) = home_dir() {
                return expand_tilde(custom, &home);
            }
            return custom.to_path_buf();
        }
        self.config_dir.join("fleet-hosts")
    }

    pub fn inventory_seen_file(&self) -> PathBuf {
        self.state_dir.join("inventory-seen.json")
    }

    pub fn available_versions_cache_file(&self) -> PathBuf {
        self.cache_dir.join("available-versions.json")
    }

    pub fn release_notes_cache_file(&self) -> PathBuf {
        self.cache_dir.join("release-notes.json")
    }

    pub fn observed_bundles_file(&self) -> PathBuf {
        self.state_dir.join("observed-bundles.json")
    }

    pub fn npm_bin(&self) -> PathBuf {
        #[cfg(windows)]
        {
            self.npm_prefix.clone()
        }
        #[cfg(not(windows))]
        {
            self.npm_prefix.join("bin")
        }
    }

    pub fn ensure_private_dir(path: &Path) -> Result<()> {
        ensure_private_dir(path)
    }

    pub fn write_private_atomic(path: &Path, data: &[u8]) -> Result<()> {
        write_private_atomic(path, data)
    }

    pub fn write_private_atomic_nosync(path: &Path, data: &[u8]) -> Result<()> {
        write_private_atomic_nosync(path, data)
    }

    pub fn home_dir() -> Result<PathBuf> {
        home_dir()
    }
}

fn resolve_under_state_dir(
    cfg: &Config,
    home: &Path,
    root: PathBuf,
    local_bin: PathBuf,
) -> Paths {
    #[cfg(target_os = "macos")]
    {
        let cache_dir = root.join("cache");
        let npm_prefix = cfg
            .npm_prefix
            .as_deref()
            .map(|p| expand_tilde(p, home))
            .unwrap_or_else(|| root.join("npm"));
        Paths {
            config_dir: root.clone(),
            data_dir: root.clone(),
            state_dir: root.clone(),
            logs_dir: root.join("logs"),
            fleet_dir: root.join("fleet"),
            runs_dir: cache_dir.join("runs"),
            http_cache_dir: cache_dir.join("http-etag"),
            runtime_dir: cache_dir.join("runtime"),
            cache_dir,
            npm_prefix,
            local_bin,
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        let config_dir = root.join("config");
        let data_dir = root.join("data");
        let state_dir = root.join("state");
        let cache_dir = root.join("cache");
        let runtime_dir = root.join("run");
        let npm_prefix = cfg
            .npm_prefix
            .as_deref()
            .map(|p| expand_tilde(p, home))
            .unwrap_or_else(|| data_dir.join("npm"));
        Paths {
            logs_dir: state_dir.join("logs"),
            fleet_dir: state_dir.join("fleet"),
            runs_dir: state_dir.join("runs"),
            http_cache_dir: cache_dir.join("http-etag"),
            config_dir,
            data_dir,
            state_dir,
            cache_dir,
            runtime_dir,
            npm_prefix,
            local_bin,
        }
    }
}

/// Resolves the current user's home directory without external crates.
pub fn home_dir() -> Result<PathBuf> {
    #[cfg(windows)]
    {
        if let Some(raw) = std::env::var_os("USERPROFILE") {
            let p = PathBuf::from(raw);
            if p.is_absolute() {
                return Ok(p);
            }
        }
        if let (Some(drive), Some(path)) = (
            std::env::var_os("HOMEDRIVE"),
            std::env::var_os("HOMEPATH"),
        ) {
            let mut combined = drive;
            combined.push(path);
            let p = PathBuf::from(combined);
            if p.is_absolute() {
                return Ok(p);
            }
        }
        Err(AiupError::Config(
            "cannot determine home directory from USERPROFILE or HOMEDRIVE/HOMEPATH".to_string(),
        ))
    }

    #[cfg(unix)]
    {
        if let Some(raw) = std::env::var_os("HOME") {
            let p = PathBuf::from(raw);
            if p.is_absolute() {
                return Ok(p);
            }
        }
        if let Some(p) = unix_passwd_home() {
            return Ok(p);
        }
        Err(AiupError::Config(
            "cannot determine home directory from HOME or passwd entry".to_string(),
        ))
    }
}

#[cfg(unix)]
fn unix_passwd_home() -> Option<PathBuf> {
    use std::ffi::{CStr, OsStr};
    use std::os::unix::ffi::OsStrExt;

    let uid = unsafe { libc::getuid() };
    let mut pwd = std::mem::MaybeUninit::<libc::passwd>::zeroed();
    let mut buf_len = 4096usize;
    let mut result: *mut libc::passwd = std::ptr::null_mut();

    loop {
        let mut buf = vec![0u8; buf_len];
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                pwd.as_mut_ptr(),
                buf.as_mut_ptr().cast::<libc::c_char>(),
                buf.len(),
                &mut result,
            )
        };
        if rc == libc::ERANGE && buf_len < 65_536 {
            buf_len = (buf_len * 2).min(65_536);
            continue;
        }
        if rc != 0 || result.is_null() {
            return None;
        }

        let pwd = unsafe { pwd.assume_init() };
        if pwd.pw_dir.is_null() {
            return None;
        }
        let cstr = unsafe { CStr::from_ptr(pwd.pw_dir.cast_const()) };
        let path = PathBuf::from(OsStr::from_bytes(cstr.to_bytes()));
        return if path.is_absolute() { Some(path) } else { None };
    }
}

fn default_local_bin(home: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        local_appdata(home).join("Programs").join("aiup").join("bin")
    }
    #[cfg(not(windows))]
    {
        home.join(".local").join("bin")
    }
}

#[cfg(windows)]
fn local_appdata(home: &Path) -> PathBuf {
    if let Some(raw) = std::env::var_os("LOCALAPPDATA") {
        let p = PathBuf::from(raw);
        if p.is_absolute() {
            return p;
        }
    }
    home.join("AppData").join("Local")
}

#[cfg(all(unix, not(target_os = "macos")))]
fn xdg_dir(var: &str, fallback: PathBuf) -> PathBuf {
    if let Some(raw) = std::env::var_os(var) {
        let p = PathBuf::from(raw);
        if p.is_absolute() {
            return p;
        }
    }
    fallback
}

#[cfg(all(unix, not(target_os = "macos")))]
fn private_xdg_runtime_dir() -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;

    let raw = std::env::var_os("XDG_RUNTIME_DIR")?;
    let path = PathBuf::from(raw);
    if !path.is_absolute() {
        return None;
    }
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.file_type().is_dir() {
        return None;
    }
    let uid = unsafe { libc::getuid() };
    if meta.uid() != uid {
        return None;
    }
    if (meta.mode() & 0o7777) != PRIVATE_DIR_MODE {
        return None;
    }
    Some(path)
}

fn expand_tilde(path: &Path, home: &Path) -> PathBuf {
    let Some(s) = path.to_str() else {
        return path.to_path_buf();
    };
    if s == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = s.strip_prefix("~/") {
        return home.join(rest);
    }
    #[cfg(windows)]
    if let Some(rest) = s.strip_prefix("~\\") {
        return home.join(rest);
    }
    path.to_path_buf()
}

fn refuse_symlink(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(AiupError::Other(format!(
            "refusing symbolic-link state path: {}",
            path.display()
        ))),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(AiupError::Io(err)),
    }
}

/// Creates a private directory (mode 0700 on Unix) and refuses symbolic links.
pub fn ensure_private_dir(path: &Path) -> Result<()> {
    refuse_symlink(path)?;

    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(PRIVATE_DIR_MODE);
    }

    if let Err(err) = builder.create(path) {
        if err.kind() != ErrorKind::AlreadyExists {
            return Err(AiupError::Io(err));
        }
    }

    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(AiupError::Other(format!(
            "refusing symbolic-link state path: {}",
            path.display()
        )));
    }
    if !meta.file_type().is_dir() {
        return Err(AiupError::Other(format!(
            "not a directory: {}",
            path.display()
        )));
    }
    Ok(())
}

/// Atomically writes `data` to `path` via a mode 0600 sibling temp file and rename.
/// Refuses symbolic links at the target path and parent directory.
pub fn write_private_atomic(path: &Path, data: &[u8]) -> Result<()> {
    write_private_atomic_impl(path, data, true)
}

/// Atomically writes `bytes` to `path` via a mode 0600 sibling temp file and rename
/// without calling `sync_all`. Intended for rebuildable caches.
pub fn write_private_atomic_nosync(path: &Path, bytes: &[u8]) -> Result<()> {
    write_private_atomic_impl(path, bytes, false)
}

fn write_private_atomic_impl(path: &Path, data: &[u8], sync: bool) -> Result<()> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    ensure_private_dir(parent)?;

    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(AiupError::Other(format!(
                "refusing symbolic-link target path: {}",
                path.display()
            )));
        }
        Ok(meta) if meta.file_type().is_dir() => {
            return Err(AiupError::Other(format!(
                "cannot overwrite directory with file: {}",
                path.display()
            )));
        }
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(AiupError::Io(err)),
    }

    let base_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("tmp");

    let mut created: Option<(PathBuf, fs::File)> = None;
    for _ in 0..16 {
        let candidate = parent.join(format!(".{base_name}.{}.next", timeutil::random_hex(8)));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(PRIVATE_FILE_MODE);
        }
        match opts.open(&candidate) {
            Ok(file) => {
                created = Some((candidate, file));
                break;
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(AiupError::Io(err)),
        }
    }

    let (tmp_path, mut file) = created.ok_or_else(|| {
        AiupError::Other(format!(
            "could not allocate temporary file next to {}",
            path.display()
        ))
    })?;

    let write_res = (|| -> Result<()> {
        file.write_all(data)?;
        if sync {
            file.sync_all()?;
        }
        Ok(())
    })();

    drop(file);

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = refuse_symlink(path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = rename_atomic(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(AiupError::Io(err));
    }

    Ok(())
}

pub(crate) fn rename_atomic(src: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        const ERROR_SHARING_VIOLATION: i32 = 32;
        const RETRY_DELAYS_MS: [u64; 5] = [10, 20, 30, 40, 50];
        let mut last_err = match fs::rename(src, dst) {
            Ok(()) => return Ok(()),
            Err(err) => err,
        };
        for delay_ms in RETRY_DELAYS_MS {
            let transient = last_err.kind() == ErrorKind::PermissionDenied
                || last_err.raw_os_error() == Some(ERROR_SHARING_VIOLATION);
            if !transient {
                return Err(last_err);
            }
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            match fs::rename(src, dst) {
                Ok(()) => return Ok(()),
                Err(err) => last_err = err,
            }
        }
        Err(last_err)
    }
    #[cfg(not(windows))]
    {
        fs::rename(src, dst)
    }
}
