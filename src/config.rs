//! Environment variable configuration with validated defaults and clamps.

use std::path::PathBuf;

pub const DEFAULT_REPO_RAW: &str = "https://raw.githubusercontent.com/travisjneuman/aiup";
pub const DEFAULT_PROVIDER_MAX_BYTES: usize = 1_048_576;

#[derive(Debug, Clone)]
pub struct Config {
    // Booleans
    pub no_color: bool,
    pub no_pager: bool,
    pub ascii: bool,
    pub allow_root: bool,
    pub no_modify_path: bool,
    pub no_sudo: bool,
    pub cleanup_caches: bool,
    pub parallel: bool,
    pub release_notes: bool,
    pub npm_provenance_check: bool,
    pub brew_attestations: bool,
    pub brew_prefetch: bool,

    // Numbers
    pub log_limit: usize,
    pub heartbeat_seconds: u64,
    pub check_workers: usize,
    pub http_check_workers: usize,
    pub tui_prefetch_workers: usize,
    pub inventory_cache_ttl: u64,
    pub tui_cache_ttl: u64,
    pub tui_session_ttl: u64,
    pub available_version_cache_ttl: u64,
    pub available_version_failure_ttl: u64,
    pub available_version_provider_timeout: u64,
    pub available_version_cache_limit: usize,
    pub run_provider_timeout: u64,
    pub provider_max_bytes: usize,

    // Optional paths and strings
    pub state_dir: Option<PathBuf>,
    pub local_bin: Option<PathBuf>,
    pub npm_prefix: Option<PathBuf>,
    pub catalog_dir: Option<PathBuf>,
    pub fleet_file: Option<PathBuf>,
    pub opencode_bin_dir: Option<PathBuf>,
    pub hermes_home: Option<PathBuf>,
    pub profile: Option<String>,
    pub repo_raw: Option<String>,
    pub release_url: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self::from_env()
    }
}

impl Config {
    pub fn from_env() -> Self {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    pub fn from_lookup<F>(get: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let cpus = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(4);

        let check_workers = match parse_ascii_usize(&get, "AIUP_CHECK_WORKERS") {
            Some(v) => v.clamp(2, 6),
            None => (cpus / 2).clamp(2, 6),
        };

        let http_check_workers = match parse_ascii_usize(&get, "AIUP_HTTP_CHECK_WORKERS") {
            Some(v) => v.clamp(2, 32),
            None => 16,
        };

        let log_limit = parse_ascii_usize(&get, "AIUP_LOG_LIMIT")
            .unwrap_or(20)
            .clamp(1, 100);

        let heartbeat_seconds = parse_ascii_u64(&get, "AIUP_HEARTBEAT_SECONDS")
            .unwrap_or(5)
            .max(1);

        let tui_prefetch_workers = parse_ascii_usize(&get, "AIUP_TUI_PREFETCH_WORKERS")
            .unwrap_or(2)
            .clamp(2, 3);

        let provider_max_bytes = parse_ascii_usize(&get, "AIUP_PROVIDER_MAX_BYTES")
            .filter(|&v| v > 0)
            .unwrap_or(DEFAULT_PROVIDER_MAX_BYTES);

        Self {
            no_color: opt_non_empty(&get, "NO_COLOR").is_some(),
            no_pager: match opt_non_empty(&get, "AIUP_NO_PAGER") {
                None => false,
                Some(v) => v != "0",
            },
            ascii: flag_eq_one(&get, "AIUP_ASCII"),
            allow_root: flag_eq_one(&get, "AIUP_ALLOW_ROOT"),
            no_modify_path: flag_eq_one(&get, "AIUP_NO_MODIFY_PATH"),
            no_sudo: flag_eq_one(&get, "AIUP_NO_SUDO"),
            cleanup_caches: flag_default_on(&get, "AIUP_CLEANUP_CACHES"),
            parallel: flag_default_on(&get, "AIUP_PARALLEL"),
            release_notes: flag_default_on(&get, "AIUP_RELEASE_NOTES"),
            npm_provenance_check: flag_default_on(&get, "AIUP_NPM_PROVENANCE_CHECK"),
            brew_attestations: flag_default_on(&get, "AIUP_BREW_ATTESTATIONS"),
            brew_prefetch: flag_default_on(&get, "AIUP_BREW_PREFETCH"),

            log_limit,
            heartbeat_seconds,
            check_workers,
            http_check_workers,
            tui_prefetch_workers,
            inventory_cache_ttl: parse_ascii_u64(&get, "AIUP_INVENTORY_CACHE_TTL").unwrap_or(300),
            tui_cache_ttl: parse_ascii_u64(&get, "AIUP_TUI_CACHE_TTL").unwrap_or(300),
            tui_session_ttl: parse_ascii_u64(&get, "AIUP_TUI_SESSION_TTL").unwrap_or(86_400),
            available_version_cache_ttl: parse_ascii_u64(&get, "AIUP_AVAILABLE_VERSION_CACHE_TTL")
                .unwrap_or(900),
            available_version_failure_ttl: parse_ascii_u64(
                &get,
                "AIUP_AVAILABLE_VERSION_FAILURE_TTL",
            )
            .unwrap_or(60),
            available_version_provider_timeout: parse_ascii_u64(
                &get,
                "AIUP_AVAILABLE_VERSION_PROVIDER_TIMEOUT",
            )
            .filter(|&v| v > 0)
            .unwrap_or(5),
            available_version_cache_limit: parse_ascii_usize(
                &get,
                "AIUP_AVAILABLE_VERSION_CACHE_LIMIT",
            )
            .unwrap_or(512),
            run_provider_timeout: parse_ascii_u64(&get, "AIUP_RUN_PROVIDER_TIMEOUT")
                .filter(|&v| v > 0)
                .unwrap_or(60),
            provider_max_bytes,

            state_dir: opt_path(&get, "AIUP_STATE_DIR"),
            local_bin: opt_path(&get, "AIUP_LOCAL_BIN"),
            npm_prefix: opt_path(&get, "AIUP_NPM_PREFIX"),
            catalog_dir: opt_path(&get, "AIUP_CATALOG_DIR"),
            fleet_file: opt_path(&get, "AIUP_FLEET_FILE"),
            opencode_bin_dir: opt_path(&get, "AIUP_OPENCODE_BIN_DIR"),
            hermes_home: opt_path(&get, "AIUP_HERMES_HOME"),
            profile: opt_non_empty(&get, "AIUP_PROFILE"),
            repo_raw: opt_non_empty(&get, "AIUP_REPO_RAW"),
            release_url: opt_non_empty(&get, "AIUP_RELEASE_URL"),
        }
    }

    pub fn profile_enabled(&self) -> bool {
        match self.profile.as_deref() {
            Some(v) => !v.is_empty() && v != "0",
            None => false,
        }
    }

    pub fn effective_repo_raw(&self) -> &str {
        self.repo_raw.as_deref().unwrap_or(DEFAULT_REPO_RAW)
    }

    pub fn effective_release_url(&self) -> String {
        if let Some(url) = &self.release_url {
            return url.clone();
        }
        format!(
            "{}/main/macos/release",
            self.effective_repo_raw().trim_end_matches('/')
        )
    }
}

fn opt_non_empty<F>(get: &F, name: &str) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    get(name).filter(|v| !v.is_empty())
}

fn opt_path<F>(get: &F, name: &str) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    opt_non_empty(get, name).map(PathBuf::from)
}

fn flag_default_on<F>(get: &F, name: &str) -> bool
where
    F: Fn(&str) -> Option<String>,
{
    get(name).as_deref() != Some("0")
}

fn flag_eq_one<F>(get: &F, name: &str) -> bool
where
    F: Fn(&str) -> Option<String>,
{
    get(name).as_deref() == Some("1")
}

fn parse_ascii_u64<F>(get: &F, name: &str) -> Option<u64>
where
    F: Fn(&str) -> Option<String>,
{
    let raw = opt_non_empty(get, name)?;
    if !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<u64>().ok()
}

fn parse_ascii_usize<F>(get: &F, name: &str) -> Option<usize>
where
    F: Fn(&str) -> Option<String>,
{
    let raw = opt_non_empty(get, name)?;
    if !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<usize>().ok()
}
