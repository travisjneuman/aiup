use std::collections::{BTreeSet, HashMap};
use std::fs::{self, OpenOptions};
use std::future::Future;
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

use reqwest::header::{
    ACCEPT, AUTHORIZATION, ETAG, HeaderMap, HeaderName, HeaderValue, IF_MODIFIED_SINCE,
    IF_NONE_MATCH, LAST_MODIFIED, LOCATION, RETRY_AFTER,
};
use reqwest::redirect::Policy;
use reqwest::{Client, StatusCode, Url};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::OnceCell;
use tokio::task::JoinSet;

use crate::AIUP_VERSION;
use crate::config::Config;
use crate::error::{AiupError, Result};
use crate::paths::Paths;
use crate::timeutil::unix_secs;

const MAX_REDIRECTS: usize = 5;
const CONNECT_TIMEOUT_SECS: u64 = 10;
const POOL_IDLE_TIMEOUT_SECS: u64 = 90;
const POOL_MAX_IDLE_PER_HOST: usize = 8;
const TCP_KEEPALIVE_SECS: u64 = 30;

const DEFAULT_TIMEOUT_SECS: u64 = 10;
const DEFAULT_MAX_BYTES: usize = 4 * 1024 * 1024;
const PYPI_API_MAX_BYTES: usize = 16 * 1024 * 1024;
const PYPI_STREAM_INITIAL_CAP: usize = 32 * 1024;
const STREAM_INITIAL_CAP_MAX: usize = 4 * 1024 * 1024;
const CACHE_OFFLOAD_THRESHOLD: usize = 64 * 1024;
const NOT_MODIFIED_META_SKIP_SECS: u64 = 60;
const AUR_RPC_BATCH_SIZE: usize = 100;
const AUR_RPC_MAX_BYTES: usize = 4 * 1024 * 1024;
const AUR_RPC_MAX_CONCURRENT: usize = 4;
const BREW_API_MAX_BYTES: usize = 32 * 1024 * 1024;
const BREW_MIN_TIMEOUT_SECS: u64 = 30;
const GITHUB_DEFAULT_RETRY_SECS: u64 = 3600;
const GITHUB_MAX_BLOCK_SECS: u64 = 7200;

const GITHUB_RELEASE_CDN_HOSTS: &[&str] = &[
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GithubRelease {
    pub tag: String,
    pub version: String,
    pub body: String,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CacheMeta {
    url: String,
    etag: Option<String>,
    last_modified: Option<String>,
    cached_at_secs: u64,
    body_sha256: String,
}

#[derive(Clone)]
enum SharedFetchOutcome {
    Ok(Arc<Vec<u8>>),
    NotFound,
    ForbiddenOrRateLimited {
        status: StatusCode,
        headers: HeaderMap,
    },
}

impl SharedFetchOutcome {
    fn from_outcome(outcome: FetchOutcome) -> Self {
        match outcome {
            FetchOutcome::Ok(bytes) => Self::Ok(Arc::new(bytes)),
            FetchOutcome::NotFound => Self::NotFound,
            FetchOutcome::ForbiddenOrRateLimited { status, headers } => {
                Self::ForbiddenOrRateLimited { status, headers }
            }
        }
    }

    fn into_outcome(self) -> FetchOutcome {
        match self {
            Self::Ok(arc) => {
                let bytes = Arc::try_unwrap(arc).unwrap_or_else(|shared| (*shared).clone());
                FetchOutcome::Ok(bytes)
            }
            Self::NotFound => FetchOutcome::NotFound,
            Self::ForbiddenOrRateLimited { status, headers } => {
                FetchOutcome::ForbiddenOrRateLimited { status, headers }
            }
        }
    }
}

#[derive(Clone)]
enum SharedNetError {
    Http(String),
    Timeout(String),
    Other(String),
}

impl SharedNetError {
    fn from_aiup(err: &AiupError) -> Self {
        match err {
            AiupError::Timeout(msg) => Self::Timeout(msg.clone()),
            AiupError::Http(msg) => Self::Http(msg.clone()),
            other => Self::Other(other.to_string()),
        }
    }

    fn into_aiup(self) -> AiupError {
        match self {
            Self::Http(msg) => AiupError::Http(msg),
            Self::Timeout(msg) => AiupError::Timeout(msg),
            Self::Other(msg) => AiupError::Other(msg),
        }
    }
}

type InFlightResult = std::result::Result<SharedFetchOutcome, SharedNetError>;
type InFlightCell = Arc<OnceCell<InFlightResult>>;
type InFlightMap = Arc<Mutex<HashMap<String, InFlightCell>>>;

struct InFlightGuard<'a> {
    map: &'a InFlightMap,
    key: String,
    cell: InFlightCell,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        let finished = self.cell.get().is_some();
        if !finished && Arc::strong_count(&self.cell) > 2 {
            return;
        }
        let mut guard = self.map.lock().unwrap_or_else(|err| err.into_inner());
        if guard
            .get(&self.key)
            .is_some_and(|stored| Arc::ptr_eq(stored, &self.cell))
            && (finished || (self.cell.get().is_none() && Arc::strong_count(&self.cell) == 2))
        {
            guard.remove(&self.key);
        }
    }
}

#[derive(Serialize, Deserialize)]
struct PypiResp {
    info: Option<PypiInfo>,
}

#[derive(Serialize, Deserialize)]
struct PypiInfo {
    version: Option<String>,
}

#[derive(Clone)]
pub struct NetClient {
    client: Arc<Client>,
    no_redirect_client: Arc<OnceCell<Client>>,
    http_cache_dir: PathBuf,
    default_timeout_secs: u64,
    default_max_bytes: usize,
    cache_ttl_secs: u64,
    default_refresh: bool,
    github_blocked_until: Arc<AtomicU64>,
    in_flight: InFlightMap,
}

enum FetchOutcome {
    Ok(Vec<u8>),
    NotFound,
    ForbiddenOrRateLimited {
        status: StatusCode,
        headers: HeaderMap,
    },
}

struct TempFileGuard {
    path: PathBuf,
    disarmed: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            disarmed: false,
        }
    }

    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if !self.disarmed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl NetClient {
    pub fn new(config: &Config, paths: &Paths) -> Result<Self> {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();

        let redirect_policy = Policy::custom(|attempt| {
            if attempt.previous().len() > MAX_REDIRECTS {
                return attempt.error("too many redirects");
            }
            if attempt.url().scheme() != "https" {
                return attempt.error("refused redirect away from https");
            }
            if has_userinfo(attempt.url()) {
                return attempt.error("refused redirect with userinfo");
            }
            if attempt.url().port().is_some() {
                return attempt.error("refused redirect to non-default port");
            }
            attempt.follow()
        });

        let client = build_http_client(redirect_policy)?;

        let default_timeout_secs = if config.available_version_provider_timeout > 0 {
            config.available_version_provider_timeout
        } else {
            DEFAULT_TIMEOUT_SECS
        };

        let default_max_bytes = if config.provider_max_bytes > 0 {
            config.provider_max_bytes
        } else {
            DEFAULT_MAX_BYTES
        };

        Ok(Self {
            client: Arc::new(client),
            no_redirect_client: Arc::new(OnceCell::new()),
            http_cache_dir: paths.http_cache_dir.clone(),
            default_timeout_secs,
            default_max_bytes,
            cache_ttl_secs: config.available_version_cache_ttl,
            default_refresh: false,
            github_blocked_until: Arc::new(AtomicU64::new(0)),
            in_flight: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub fn with_refresh(mut self, refresh: bool) -> Self {
        self.default_refresh = refresh;
        self
    }

    pub fn cache_ttl_secs(&self) -> u64 {
        self.cache_ttl_secs
    }

    pub(crate) async fn no_redirect_client(&self) -> Result<&Client> {
        self.no_redirect_client
            .get_or_try_init(|| async { build_http_client(Policy::none()) })
            .await
    }

    pub fn default_timeout_secs(&self) -> u64 {
        self.default_timeout_secs
    }

    pub fn default_max_bytes(&self) -> usize {
        self.default_max_bytes
    }

    pub fn is_github_rate_limited(&self) -> bool {
        self.github_blocked_until.load(Ordering::Relaxed) > unix_secs()
    }

    pub async fn get_bytes_cached(
        &self,
        url: &str,
        timeout_secs: u64,
        max_bytes: usize,
    ) -> Result<Vec<u8>> {
        self.fetch_bytes_with_headers(url, None, timeout_secs, max_bytes, false)
            .await
    }

    async fn fetch_bytes_with_headers(
        &self,
        url: &str,
        extra_headers: Option<&HeaderMap>,
        timeout_secs: u64,
        max_bytes: usize,
        refresh: bool,
    ) -> Result<Vec<u8>> {
        match self
            .fetch_cached_internal(url, extra_headers, timeout_secs, max_bytes, false, refresh)
            .await?
        {
            FetchOutcome::Ok(bytes) => Ok(bytes),
            FetchOutcome::NotFound => Err(AiupError::Http(format!("HTTP 404 for {url}"))),
            FetchOutcome::ForbiddenOrRateLimited { status, .. } => Err(AiupError::Http(format!(
                "HTTP {} for {url}",
                status.as_u16()
            ))),
        }
    }

    pub async fn get_text_cached(
        &self,
        url: &str,
        timeout_secs: u64,
        max_bytes: usize,
    ) -> Result<String> {
        let bytes = self.get_bytes_cached(url, timeout_secs, max_bytes).await?;
        Ok(match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(err) => String::from_utf8_lossy(&err.into_bytes()).into_owned(),
        })
    }

    pub async fn get_json_cached<T: DeserializeOwned>(
        &self,
        url: &str,
        timeout_secs: u64,
        max_bytes: usize,
    ) -> Result<T> {
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));

        let bytes = self
            .fetch_bytes_with_headers(url, Some(&headers), timeout_secs, max_bytes, false)
            .await?;

        let parsed = serde_json::from_slice(&bytes)?;
        Ok(parsed)
    }

    pub async fn download_to_file(
        &self,
        url: &str,
        dest: &Path,
        allowed_hosts: &[&str],
        timeout_secs: u64,
        max_bytes: usize,
    ) -> Result<String> {
        let initial_url = parse_https_url(url)?;
        if initial_url.port().is_some() {
            return Err(AiupError::Http(format!(
                "refused download from non-default port for {url}"
            )));
        }
        let initial_host = normalized_host(&initial_url)
            .ok_or_else(|| AiupError::Http(format!("URL has no host: {url}")))?;
        if !allowed_hosts.is_empty()
            && !allowed_hosts
                .iter()
                .any(|rule| host_matches_rule(&initial_host, rule))
        {
            return Err(AiupError::Http(format!(
                "refused download from untrusted host {initial_host}"
            )));
        }

        if is_symlink_path(dest) {
            return Err(AiupError::Other(format!(
                "refusing symlink download destination: {}",
                dest.display()
            )));
        }

        let parent_dir = match dest.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };

        if parent_dir != Path::new(".") {
            if is_symlink_path(parent_dir) {
                return Err(AiupError::Other(format!(
                    "refusing symlink download directory: {}",
                    parent_dir.display()
                )));
            }
            let _ = Paths::ensure_private_dir(parent_dir)?;
        }

        let no_redirect_client = self.no_redirect_client().await?;
        let effective_timeout = timeout_secs.max(1);
        let timeout = Duration::from_secs(effective_timeout);
        let start = Instant::now();
        let mut current_url = initial_url.clone();
        let mut current_host = initial_host.clone();
        let mut hops = 0;
        let mut resp = loop {
            let remaining = timeout
                .checked_sub(start.elapsed())
                .filter(|remaining| !remaining.is_zero())
                .ok_or_else(|| {
                    AiupError::Timeout(format!(
                        "download timed out after {effective_timeout}s for {url}"
                    ))
                })?;
            let response = no_redirect_client
                .get(current_url.clone())
                .timeout(remaining)
                .send()
                .await
                .map_err(|err| map_reqwest_error(url, err.without_url()))?;

            if !matches!(
                response.status(),
                StatusCode::MOVED_PERMANENTLY
                    | StatusCode::FOUND
                    | StatusCode::SEE_OTHER
                    | StatusCode::TEMPORARY_REDIRECT
                    | StatusCode::PERMANENT_REDIRECT
            ) {
                break response;
            }
            if hops == MAX_REDIRECTS {
                return Err(AiupError::Http(format!(
                    "too many download redirects for {url}"
                )));
            }

            let location = response
                .headers()
                .get(LOCATION)
                .and_then(|header| header.to_str().ok())
                .ok_or_else(|| {
                    AiupError::Http(format!("invalid download redirect location for {url}"))
                })?;
            let next_url = current_url.join(location).map_err(|err| {
                AiupError::Http(format!("invalid download redirect for {url}: {err}"))
            })?;
            if next_url.scheme() != "https" {
                return Err(AiupError::Http(format!(
                    "refused non-https download redirect for {url}"
                )));
            }
            if has_userinfo(&next_url) {
                return Err(AiupError::Http(format!(
                    "refused download redirect with userinfo for {url}"
                )));
            }
            if next_url.port().is_some() {
                return Err(AiupError::Http(format!(
                    "refused download redirect to non-default port for {url}"
                )));
            }
            let next_host = normalized_host(&next_url).ok_or_else(|| {
                AiupError::Http(format!("download redirect has no host for {url}"))
            })?;
            if !download_host_allowed(
                &initial_host,
                &current_host,
                &next_url,
                &next_host,
                allowed_hosts,
            ) {
                return Err(AiupError::Http(format!(
                    "refused download redirect from {current_host} to untrusted host {next_host}"
                )));
            }

            current_url = next_url;
            current_host = next_host;
            hops += 1;
        };

        let status = resp.status();
        if !status.is_success() {
            return Err(AiupError::Http(format!(
                "download failed with HTTP {} for {url}",
                status.as_u16()
            )));
        }

        if let Some(len) = resp.content_length() {
            if len > max_bytes as u64 {
                return Err(AiupError::Http(format!(
                    "download for {url} exceeds max size of {max_bytes} bytes (content-length {len})"
                )));
            }
        }

        let (temp_path, file) = create_private_temp_file(parent_dir)?;
        let mut guard = TempFileGuard::new(temp_path.clone());
        let mut writer = BufWriter::new(file);
        let mut hasher = Sha256::new();
        let mut total_bytes: usize = 0;

        loop {
            let remaining = timeout
                .checked_sub(start.elapsed())
                .filter(|remaining| !remaining.is_zero())
                .ok_or_else(|| {
                    AiupError::Timeout(format!(
                        "download timed out after {effective_timeout}s for {url}"
                    ))
                })?;
            let next_chunk = tokio::time::timeout(remaining, resp.chunk())
                .await
                .map_err(|_| {
                    AiupError::Timeout(format!(
                        "download timed out after {effective_timeout}s for {url}"
                    ))
                })?
                .map_err(|err| map_reqwest_error(url, err.without_url()))?;
            let Some(chunk) = next_chunk else {
                break;
            };
            let slice = &chunk[..];
            let next_total = total_bytes.saturating_add(slice.len());
            if next_total > max_bytes {
                return Err(AiupError::Http(format!(
                    "download for {url} exceeded max size of {max_bytes} bytes"
                )));
            }
            hasher.update(slice);
            writer.write_all(slice)?;
            total_bytes = next_total;
        }

        writer.flush()?;
        let file = writer.into_inner().map_err(|err| err.into_error())?;
        file.sync_all()?;
        drop(file);

        #[cfg(unix)]
        {
            fs::set_permissions(&temp_path, fs::Permissions::from_mode(0o600))?;
        }

        if is_symlink_path(dest) {
            return Err(AiupError::Other(format!(
                "refusing symlink download destination: {}",
                dest.display()
            )));
        }

        crate::paths::rename_atomic(&temp_path, dest)?;
        guard.disarm();

        let digest = hasher.finalize();
        Ok(hex_lower(&digest))
    }

    pub async fn npm_latest(&self, pkg: &str) -> Result<Option<String>> {
        let trimmed = pkg.trim();
        if !is_valid_npm_package_name(trimmed) {
            return Ok(None);
        }
        let encoded = encode_npm_package(trimmed);
        let url = format!("https://registry.npmjs.org/{encoded}/latest");

        #[derive(Deserialize)]
        struct NpmLatest {
            version: Option<String>,
        }

        let Some(parsed) = self
            .get_json_cached_opt::<NpmLatest>(&url, self.default_timeout_secs, self.default_max_bytes)
            .await?
        else {
            return Ok(None);
        };

        Ok(clean_nonempty(parsed.version))
    }

    pub async fn pypi_latest(&self, pkg: &str) -> Result<Option<String>> {
        let trimmed = pkg.trim();
        if trimmed.is_empty() || trimmed.contains('/') || has_dot_segments(trimmed) {
            return Ok(None);
        }
        let encoded = percent_encode_component(trimmed);
        let url = format!("https://pypi.org/pypi/{encoded}/json");

        match self.fetch_pypi_cached(&url, false).await? {
            FetchOutcome::Ok(bytes) => {
                let parsed: PypiResp = serde_json::from_slice(&bytes)?;
                Ok(parsed.info.and_then(|info| clean_nonempty(info.version)))
            }
            FetchOutcome::NotFound => Ok(None),
            FetchOutcome::ForbiddenOrRateLimited { status, .. } => Err(AiupError::Http(format!(
                "HTTP {} for {url}",
                status.as_u16()
            ))),
        }
    }

    pub async fn crates_latest(&self, pkg: &str) -> Result<Option<String>> {
        let trimmed = pkg.trim();
        if trimmed.is_empty() || trimmed.contains('/') || has_dot_segments(trimmed) {
            return Ok(None);
        }
        let encoded = percent_encode_component(trimmed);
        let url = format!("https://crates.io/api/v1/crates/{encoded}");

        #[derive(Deserialize)]
        struct CratesResp {
            #[serde(rename = "crate")]
            krate: Option<CrateInfo>,
        }

        #[derive(Deserialize)]
        struct CrateInfo {
            max_stable_version: Option<String>,
            max_version: Option<String>,
        }

        let Some(parsed) = self
            .get_json_cached_opt::<CratesResp>(&url, self.default_timeout_secs, self.default_max_bytes)
            .await?
        else {
            return Ok(None);
        };

        let Some(info) = parsed.krate else {
            return Ok(None);
        };

        Ok(clean_nonempty(info.max_stable_version).or_else(|| clean_nonempty(info.max_version)))
    }

    pub async fn go_proxy_latest(&self, module: &str) -> Result<Option<String>> {
        let trimmed = module.trim().trim_end_matches('/');
        if trimmed.is_empty() || has_dot_segments(trimmed) {
            return Ok(None);
        }

        if !go_public_proxy_allowed(trimmed) {
            return Ok(None);
        }

        let escaped = escape_go_module_path(trimmed);
        let url = format!("https://proxy.golang.org/{escaped}/@latest");

        #[derive(Deserialize)]
        struct GoProxyResp {
            #[serde(rename = "Version")]
            version: Option<String>,
        }

        let Some(parsed) = self
            .get_json_cached_opt::<GoProxyResp>(&url, self.default_timeout_secs, self.default_max_bytes)
            .await?
        else {
            return Ok(None);
        };

        Ok(clean_nonempty(parsed.version).map(|v| trim_v_prefix(&v)))
    }

    pub async fn aur_rpc_info(&self, names: &[String]) -> Result<HashMap<String, String>> {
        let unique: Vec<String> = names
            .iter()
            .map(|n| n.trim())
            .filter(|n| !n.is_empty())
            .map(ToOwned::to_owned)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();

        if unique.is_empty() {
            return Ok(HashMap::new());
        }

        #[derive(Deserialize)]
        struct AurRpcResp {
            #[serde(rename = "type")]
            resp_type: Option<String>,
            error: Option<String>,
            #[serde(default)]
            results: Vec<AurRpcEntry>,
        }

        #[derive(Deserialize)]
        struct AurRpcEntry {
            #[serde(rename = "Name")]
            name: Option<String>,
            #[serde(rename = "Version")]
            version: Option<String>,
        }

        let mut versions = HashMap::with_capacity(unique.len());
        let cap = self.default_max_bytes.max(AUR_RPC_MAX_BYTES);
        let urls: Vec<String> = unique
            .chunks(AUR_RPC_BATCH_SIZE)
            .map(|chunk| {
                let mut url = String::from("https://aur.archlinux.org/rpc/v5/info?");
                for (idx, name) in chunk.iter().enumerate() {
                    if idx > 0 {
                        url.push('&');
                    }
                    url.push_str("arg%5B%5D=");
                    url.push_str(&percent_encode_component(name));
                }
                url
            })
            .collect();

        if urls.len() == 1 {
            let parsed: AurRpcResp = self
                .get_json_cached(&urls[0], self.default_timeout_secs, cap)
                .await?;
            if parsed.resp_type.as_deref() == Some("error") {
                let reason = parsed
                    .error
                    .unwrap_or_else(|| "unknown AUR RPC error".to_string());
                return Err(AiupError::Http(format!("AUR RPC error: {reason}")));
            }
            for entry in parsed.results {
                if let (Some(name), Some(version)) =
                    (clean_nonempty(entry.name), clean_nonempty(entry.version))
                {
                    versions.insert(name, version);
                }
            }
            return Ok(versions);
        }

        let mut tasks = JoinSet::new();
        let mut iter = urls.into_iter();
        let timeout = self.default_timeout_secs;

        let spawn_next = |tasks: &mut JoinSet<Result<AurRpcResp>>, url: String| {
            let net = self.clone();
            tasks.spawn(async move {
                net.get_json_cached::<AurRpcResp>(&url, timeout, cap).await
            });
        };

        for _ in 0..AUR_RPC_MAX_CONCURRENT {
            if let Some(url) = iter.next() {
                spawn_next(&mut tasks, url);
            }
        }

        while let Some(joined) = tasks.join_next().await {
            if let Some(url) = iter.next() {
                spawn_next(&mut tasks, url);
            }
            let parsed = joined
                .map_err(|err| AiupError::Other(format!("AUR RPC task failed: {err}")))??;
            if parsed.resp_type.as_deref() == Some("error") {
                let reason = parsed
                    .error
                    .unwrap_or_else(|| "unknown AUR RPC error".to_string());
                return Err(AiupError::Http(format!("AUR RPC error: {reason}")));
            }
            for entry in parsed.results {
                if let (Some(name), Some(version)) =
                    (clean_nonempty(entry.name), clean_nonempty(entry.version))
                {
                    versions.insert(name, version);
                }
            }
        }

        Ok(versions)
    }

    pub async fn brew_formulae_bytes(&self, refresh: bool) -> Result<Vec<u8>> {
        let timeout = self.default_timeout_secs.max(BREW_MIN_TIMEOUT_SECS);
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
        self.fetch_bytes_with_headers(
            "https://formulae.brew.sh/api/formula.json",
            Some(&headers),
            timeout,
            BREW_API_MAX_BYTES,
            refresh,
        )
        .await
    }

    pub async fn brew_casks_bytes(&self, refresh: bool) -> Result<Vec<u8>> {
        let timeout = self.default_timeout_secs.max(BREW_MIN_TIMEOUT_SECS);
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
        self.fetch_bytes_with_headers(
            "https://formulae.brew.sh/api/cask.json",
            Some(&headers),
            timeout,
            BREW_API_MAX_BYTES,
            refresh,
        )
        .await
    }

    pub async fn brew_formulae_json(&self) -> Result<Value> {
        let bytes = self.brew_formulae_bytes(false).await?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    pub async fn brew_casks_json(&self) -> Result<Value> {
        let bytes = self.brew_casks_bytes(false).await?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    pub async fn github_latest_release(&self, owner_repo: &str) -> Result<Option<GithubRelease>> {
        let Some((owner, repo)) = split_valid_owner_repo(owner_repo) else {
            return Ok(None);
        };

        if self.is_github_rate_limited() {
            return Ok(None);
        }

        let url = format!("https://api.github.com/repos/{owner}/{repo}/releases/latest");
        let mut headers = HeaderMap::new();
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("application/vnd.github+json"),
        );
        headers.insert(
            HeaderName::from_static("x-github-api-version"),
            HeaderValue::from_static("2022-11-28"),
        );

        if let Some(token) = github_token_from_env() {
            if let Ok(mut auth_value) = HeaderValue::from_str(&format!("Bearer {token}")) {
                auth_value.set_sensitive(true);
                headers.insert(AUTHORIZATION, auth_value);
            }
        }

        let bytes = match self
            .fetch_cached_internal(
                &url,
                Some(&headers),
                self.default_timeout_secs,
                self.default_max_bytes,
                true,
                false,
            )
            .await?
        {
            FetchOutcome::Ok(bytes) => bytes,
            FetchOutcome::NotFound => return Ok(None),
            FetchOutcome::ForbiddenOrRateLimited { status, headers } => {
                if is_github_rate_limit_response(status, &headers) {
                    self.record_github_rate_limit(&headers);
                }
                return Ok(None);
            }
        };

        #[derive(Deserialize)]
        struct GithubReleaseApi {
            tag_name: Option<String>,
            body: Option<String>,
            html_url: Option<String>,
        }

        let parsed: GithubReleaseApi = serde_json::from_slice(&bytes)?;
        let Some(tag) = clean_nonempty(parsed.tag_name) else {
            return Ok(None);
        };

        let version = trim_v_prefix(&tag);
        let body = parsed.body.unwrap_or_default();
        let html_url = clean_nonempty(parsed.html_url).unwrap_or_else(|| {
            format!("https://github.com/{owner}/{repo}/releases/tag/{tag}")
        });

        Ok(Some(GithubRelease {
            tag,
            version,
            body,
            url: html_url,
        }))
    }

    async fn get_json_cached_opt<T: DeserializeOwned>(
        &self,
        url: &str,
        timeout_secs: u64,
        max_bytes: usize,
    ) -> Result<Option<T>> {
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));

        match self
            .fetch_cached_internal(url, Some(&headers), timeout_secs, max_bytes, true, false)
            .await?
        {
            FetchOutcome::Ok(bytes) => {
                let parsed = serde_json::from_slice(&bytes)?;
                Ok(Some(parsed))
            }
            FetchOutcome::NotFound => Ok(None),
            FetchOutcome::ForbiddenOrRateLimited { status, .. } => Err(AiupError::Http(format!(
                "HTTP {} for {url}",
                status.as_u16()
            ))),
        }
    }

    async fn singleflight<F, Fut>(&self, key: String, work: F) -> Result<FetchOutcome>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<FetchOutcome>>,
    {
        let cell = {
            let mut guard = self.in_flight.lock().unwrap_or_else(|err| err.into_inner());
            Arc::clone(
                guard
                    .entry(key.clone())
                    .or_insert_with(|| Arc::new(OnceCell::new())),
            )
        };
        let guard = InFlightGuard {
            map: &self.in_flight,
            key,
            cell,
        };
        let shared = guard
            .cell
            .get_or_init(|| async {
                match work().await {
                    Ok(outcome) => Ok(SharedFetchOutcome::from_outcome(outcome)),
                    Err(err) => Err(SharedNetError::from_aiup(&err)),
                }
            })
            .await
            .clone();
        drop(guard);
        match shared {
            Ok(outcome) => Ok(outcome.into_outcome()),
            Err(err) => Err(err.into_aiup()),
        }
    }

    fn is_ttl_fresh(&self, meta: &CacheMeta) -> bool {
        self.cache_ttl_secs > 0
            && unix_secs().saturating_sub(meta.cached_at_secs) < self.cache_ttl_secs
    }

    fn maybe_refresh_not_modified_meta(
        &self,
        url: &str,
        meta_path: &Path,
        meta: CacheMeta,
        etag: Option<String>,
        last_modified: Option<String>,
    ) {
        let new_etag = etag.or_else(|| meta.etag.clone());
        let new_last_modified = last_modified.or_else(|| meta.last_modified.clone());
        let now = unix_secs();
        let validators_unchanged =
            new_etag == meta.etag && new_last_modified == meta.last_modified;
        let recently_updated = now >= meta.cached_at_secs
            && now - meta.cached_at_secs < NOT_MODIFIED_META_SKIP_SECS;
        if !(validators_unchanged && recently_updated) {
            let updated_meta = CacheMeta {
                url: url.to_string(),
                etag: new_etag,
                last_modified: new_last_modified,
                cached_at_secs: now,
                body_sha256: meta.body_sha256,
            };
            self.write_cache_meta_only(meta_path, &updated_meta);
        }
    }

    async fn fetch_pypi_cached(&self, url: &str, refresh: bool) -> Result<FetchOutcome> {
        let effective_refresh = refresh || self.default_refresh;
        let sf_key = if effective_refresh {
            format!("pypi:refresh:{url}")
        } else {
            format!("pypi:{url}")
        };
        let cap = self.default_max_bytes.max(PYPI_API_MAX_BYTES);
        let timeout_secs = self.default_timeout_secs;

        self.singleflight(sf_key, || async move {
            let parsed_url = parse_https_url(url)?;
            let cache_key = sha256_hex(url.as_bytes());
            let meta_path = self.http_cache_dir.join(format!("{cache_key}.meta.json"));
            let body_path = self.http_cache_dir.join(format!("{cache_key}.body"));

            let cached = self.read_usable_cache_meta(url, &meta_path, &body_path, cap);

            if let Some((meta, body_len)) = cached.as_ref() {
                if !effective_refresh && self.is_ttl_fresh(meta) {
                    if let Some(body) = self.read_cached_body_fast(&body_path, cap, *body_len).await
                    {
                        return Ok(FetchOutcome::Ok(body));
                    }
                }
            }

            let mut headers = HeaderMap::new();
            headers.insert(ACCEPT, HeaderValue::from_static("application/json"));

            if let Some((meta, body_len)) = cached {
                if meta_has_validator(&meta) {
                    let outcome = self
                        .execute_pypi_get(
                            url,
                            parsed_url.clone(),
                            &headers,
                            Some(&meta),
                            timeout_secs,
                            cap,
                        )
                        .await?;

                    match outcome {
                        RawGetOutcome::NotModified {
                            etag,
                            last_modified,
                        } => {
                            if let Some(body) = self
                                .read_cached_body_verified(
                                    &body_path,
                                    cap,
                                    body_len,
                                    &meta.body_sha256,
                                )
                                .await
                            {
                                self.maybe_refresh_not_modified_meta(
                                    url,
                                    &meta_path,
                                    meta,
                                    etag,
                                    last_modified,
                                );
                                return Ok(FetchOutcome::Ok(body));
                            }
                        }
                        RawGetOutcome::Ok {
                            body,
                            etag,
                            last_modified,
                        } => {
                            let body = self
                                .write_cache_entry_owned(
                                    url,
                                    &meta_path,
                                    &body_path,
                                    body,
                                    etag,
                                    last_modified,
                                )
                                .await;
                            return Ok(FetchOutcome::Ok(body));
                        }
                        RawGetOutcome::NotFound => return Ok(FetchOutcome::NotFound),
                        RawGetOutcome::ForbiddenOrRateLimited { status, headers } => {
                            return Ok(FetchOutcome::ForbiddenOrRateLimited { status, headers });
                        }
                    }
                }
            }

            match self
                .execute_pypi_get(url, parsed_url, &headers, None, timeout_secs, cap)
                .await?
            {
                RawGetOutcome::Ok {
                    body,
                    etag,
                    last_modified,
                } => {
                    let body = self
                        .write_cache_entry_owned(
                            url,
                            &meta_path,
                            &body_path,
                            body,
                            etag,
                            last_modified,
                        )
                        .await;
                    Ok(FetchOutcome::Ok(body))
                }
                RawGetOutcome::NotModified { .. } => Err(AiupError::Http(format!(
                    "unexpected HTTP 304 without conditional request for {url}"
                ))),
                RawGetOutcome::NotFound => Ok(FetchOutcome::NotFound),
                RawGetOutcome::ForbiddenOrRateLimited { status, headers } => {
                    Ok(FetchOutcome::ForbiddenOrRateLimited { status, headers })
                }
            }
        })
        .await
    }

    async fn fetch_cached_internal(
        &self,
        url: &str,
        extra_headers: Option<&HeaderMap>,
        timeout_secs: u64,
        max_bytes: usize,
        classify_404_403_429: bool,
        refresh: bool,
    ) -> Result<FetchOutcome> {
        let effective_refresh = refresh || self.default_refresh;
        let sf_key = if effective_refresh {
            format!("refresh:{url}")
        } else {
            url.to_string()
        };

        self.singleflight(sf_key, || async move {
            let parsed_url = parse_https_url(url)?;
            let cache_key = sha256_hex(url.as_bytes());
            let meta_path = self.http_cache_dir.join(format!("{cache_key}.meta.json"));
            let body_path = self.http_cache_dir.join(format!("{cache_key}.body"));

            let cached = self.read_usable_cache_meta(url, &meta_path, &body_path, max_bytes);

            if let Some((meta, body_len)) = cached.as_ref() {
                if !effective_refresh && self.is_ttl_fresh(meta) {
                    if let Some(body) =
                        self.read_cached_body_fast(&body_path, max_bytes, *body_len).await
                    {
                        return Ok(FetchOutcome::Ok(body));
                    }
                }
            }

            if let Some((meta, body_len)) = cached {
                if meta_has_validator(&meta) {
                    let outcome = self
                        .execute_get(
                            url,
                            parsed_url.clone(),
                            extra_headers,
                            Some(&meta),
                            timeout_secs,
                            max_bytes,
                            classify_404_403_429,
                        )
                        .await?;

                    match outcome {
                        RawGetOutcome::NotModified {
                            etag,
                            last_modified,
                        } => {
                            if let Some(body) = self
                                .read_cached_body_verified(
                                    &body_path,
                                    max_bytes,
                                    body_len,
                                    &meta.body_sha256,
                                )
                                .await
                            {
                                self.maybe_refresh_not_modified_meta(
                                    url,
                                    &meta_path,
                                    meta,
                                    etag,
                                    last_modified,
                                );
                                return Ok(FetchOutcome::Ok(body));
                            }
                            // The body was unreadable or no longer matched its metadata.
                        }
                        RawGetOutcome::Ok {
                            body,
                            etag,
                            last_modified,
                        } => {
                            let body = self
                                .write_cache_entry_owned(
                                    url,
                                    &meta_path,
                                    &body_path,
                                    body,
                                    etag,
                                    last_modified,
                                )
                                .await;
                            return Ok(FetchOutcome::Ok(body));
                        }
                        RawGetOutcome::NotFound => return Ok(FetchOutcome::NotFound),
                        RawGetOutcome::ForbiddenOrRateLimited { status, headers } => {
                            return Ok(FetchOutcome::ForbiddenOrRateLimited { status, headers });
                        }
                    }
                }
            }

            match self
                .execute_get(
                    url,
                    parsed_url,
                    extra_headers,
                    None,
                    timeout_secs,
                    max_bytes,
                    classify_404_403_429,
                )
                .await?
            {
                RawGetOutcome::Ok {
                    body,
                    etag,
                    last_modified,
                } => {
                    let body = self
                        .write_cache_entry_owned(
                            url,
                            &meta_path,
                            &body_path,
                            body,
                            etag,
                            last_modified,
                        )
                        .await;
                    Ok(FetchOutcome::Ok(body))
                }
                RawGetOutcome::NotModified { .. } => Err(AiupError::Http(format!(
                    "unexpected HTTP 304 without conditional request for {url}"
                ))),
                RawGetOutcome::NotFound => Ok(FetchOutcome::NotFound),
                RawGetOutcome::ForbiddenOrRateLimited { status, headers } => {
                    Ok(FetchOutcome::ForbiddenOrRateLimited { status, headers })
                }
            }
        })
        .await
    }

    async fn execute_pypi_get(
        &self,
        url: &str,
        parsed_url: Url,
        extra_headers: &HeaderMap,
        conditional_meta: Option<&CacheMeta>,
        timeout_secs: u64,
        max_bytes: usize,
    ) -> Result<RawGetOutcome> {
        let effective_timeout = timeout_secs.max(1);
        let deadline = Instant::now() + Duration::from_secs(effective_timeout);

        let mut req_headers = extra_headers.clone();
        if let Some(meta) = conditional_meta {
            if let Some(etag) = meta.etag.as_deref() {
                if let Ok(val) = HeaderValue::from_str(etag) {
                    req_headers.insert(IF_NONE_MATCH, val);
                }
            }
            if let Some(last_modified) = meta.last_modified.as_deref() {
                if let Ok(val) = HeaderValue::from_str(last_modified) {
                    req_headers.insert(IF_MODIFIED_SINCE, val);
                }
            }
        }

        let mut resp = self
            .client
            .get(parsed_url)
            .headers(req_headers)
            .timeout(Duration::from_secs(effective_timeout))
            .send()
            .await
            .map_err(|err| map_reqwest_error(url, err))?;

        let status = resp.status();

        if status == StatusCode::NOT_MODIFIED {
            let etag = header_string(resp.headers(), &ETAG);
            let last_modified = header_string(resp.headers(), &LAST_MODIFIED);
            return Ok(RawGetOutcome::NotModified {
                etag,
                last_modified,
            });
        }
        if status == StatusCode::NOT_FOUND {
            return Ok(RawGetOutcome::NotFound);
        }
        if status == StatusCode::FORBIDDEN || status == StatusCode::TOO_MANY_REQUESTS {
            return Ok(RawGetOutcome::ForbiddenOrRateLimited {
                status,
                headers: resp.headers().clone(),
            });
        }
        if !status.is_success() {
            return Err(AiupError::Http(format!(
                "HTTP {} for {url}",
                status.as_u16()
            )));
        }

        let etag = header_string(resp.headers(), &ETAG);
        let last_modified = header_string(resp.headers(), &LAST_MODIFIED);

        let mut body = Vec::with_capacity(PYPI_STREAM_INITIAL_CAP.min(max_bytes));
        let mut scanner = PypiInfoScanner::new();
        let mut early_version: Option<Option<String>> = None;

        loop {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .filter(|remaining| !remaining.is_zero())
                .ok_or_else(|| {
                    AiupError::Timeout(format!(
                        "response read timed out after {effective_timeout}s for {url}"
                    ))
                })?;
            let next_chunk = tokio::time::timeout(remaining, resp.chunk())
                .await
                .map_err(|_| {
                    AiupError::Timeout(format!(
                        "response read timed out after {effective_timeout}s for {url}"
                    ))
                })?
                .map_err(|err| map_reqwest_error(url, err))?;
            let Some(chunk) = next_chunk else {
                break;
            };
            let slice = &chunk[..];
            if body.len().saturating_add(slice.len()) > max_bytes {
                return Err(AiupError::Http(format!(
                    "response for {url} exceeded max size of {max_bytes} bytes"
                )));
            }
            let prev_len = body.len();
            body.extend_from_slice(slice);
            if let Some((start, end)) = scanner.feed(&body[prev_len..], prev_len) {
                if let Ok(info) = serde_json::from_slice::<PypiInfo>(&body[start..end]) {
                    early_version = Some(clean_nonempty(info.version));
                    break;
                }
            }
        }
        drop(resp);

        let version = match early_version {
            Some(ver) => ver,
            None => {
                let parsed: PypiResp = serde_json::from_slice(&body)?;
                parsed.info.and_then(|info| clean_nonempty(info.version))
            }
        };

        let compact = serde_json::to_vec(&PypiResp {
            info: Some(PypiInfo { version }),
        })?;

        Ok(RawGetOutcome::Ok {
            body: compact,
            etag,
            last_modified,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_get(
        &self,
        url: &str,
        parsed_url: Url,
        extra_headers: Option<&HeaderMap>,
        conditional_meta: Option<&CacheMeta>,
        timeout_secs: u64,
        max_bytes: usize,
        classify_404_403_429: bool,
    ) -> Result<RawGetOutcome> {
        let effective_timeout = timeout_secs.max(1);
        let deadline = Instant::now() + Duration::from_secs(effective_timeout);

        let mut req_headers = extra_headers.cloned().unwrap_or_default();
        if let Some(meta) = conditional_meta {
            if let Some(etag) = meta.etag.as_deref() {
                if let Ok(val) = HeaderValue::from_str(etag) {
                    req_headers.insert(IF_NONE_MATCH, val);
                }
            }
            if let Some(last_modified) = meta.last_modified.as_deref() {
                if let Ok(val) = HeaderValue::from_str(last_modified) {
                    req_headers.insert(IF_MODIFIED_SINCE, val);
                }
            }
        }

        let mut resp = self
            .client
            .get(parsed_url)
            .headers(req_headers)
            .timeout(Duration::from_secs(effective_timeout))
            .send()
            .await
            .map_err(|err| map_reqwest_error(url, err))?;

        let status = resp.status();

        if status == StatusCode::NOT_MODIFIED {
            let etag = header_string(resp.headers(), &ETAG);
            let last_modified = header_string(resp.headers(), &LAST_MODIFIED);
            return Ok(RawGetOutcome::NotModified {
                etag,
                last_modified,
            });
        }

        if classify_404_403_429 {
            if status == StatusCode::NOT_FOUND {
                return Ok(RawGetOutcome::NotFound);
            }
            if status == StatusCode::FORBIDDEN || status == StatusCode::TOO_MANY_REQUESTS {
                return Ok(RawGetOutcome::ForbiddenOrRateLimited {
                    status,
                    headers: resp.headers().clone(),
                });
            }
        }

        if !status.is_success() {
            return Err(AiupError::Http(format!(
                "HTTP {} for {url}",
                status.as_u16()
            )));
        }

        if let Some(len) = resp.content_length() {
            if len > max_bytes as u64 {
                return Err(AiupError::Http(format!(
                    "response for {url} exceeds max size of {max_bytes} bytes (content-length {len})"
                )));
            }
        }

        let etag = header_string(resp.headers(), &ETAG);
        let last_modified = header_string(resp.headers(), &LAST_MODIFIED);

        let initial_cap = resp
            .content_length()
            .and_then(|len| usize::try_from(len).ok())
            .map(|len| len.min(max_bytes).min(STREAM_INITIAL_CAP_MAX))
            .unwrap_or(0);
        let mut body = Vec::with_capacity(initial_cap);

        loop {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .filter(|remaining| !remaining.is_zero())
                .ok_or_else(|| {
                    AiupError::Timeout(format!(
                        "response read timed out after {effective_timeout}s for {url}"
                    ))
                })?;
            let next_chunk = tokio::time::timeout(remaining, resp.chunk())
                .await
                .map_err(|_| {
                    AiupError::Timeout(format!(
                        "response read timed out after {effective_timeout}s for {url}"
                    ))
                })?
                .map_err(|err| map_reqwest_error(url, err))?;
            let Some(chunk) = next_chunk else {
                break;
            };
            let slice = &chunk[..];
            if body.len().saturating_add(slice.len()) > max_bytes {
                return Err(AiupError::Http(format!(
                    "response for {url} exceeded max size of {max_bytes} bytes"
                )));
            }
            body.extend_from_slice(slice);
        }

        Ok(RawGetOutcome::Ok {
            body,
            etag,
            last_modified,
        })
    }

    fn read_usable_cache_meta(
        &self,
        url: &str,
        meta_path: &Path,
        body_path: &Path,
        max_bytes: usize,
    ) -> Option<(CacheMeta, u64)> {
        if is_symlink_path(&self.http_cache_dir)
            || is_symlink_path(meta_path)
            || is_symlink_path(body_path)
        {
            return None;
        }

        let body_meta = fs::symlink_metadata(body_path).ok()?;
        let body_len = body_meta.len();
        if !body_meta.file_type().is_file() || body_len > max_bytes as u64 {
            return None;
        }

        let meta_bytes = read_bounded_cache_file(meta_path, 64 * 1024)?;
        let meta: CacheMeta = serde_json::from_slice(&meta_bytes).ok()?;
        if meta.url != url {
            return None;
        }

        if !meta_has_validator(&meta) && !self.is_ttl_fresh(&meta) {
            return None;
        }

        Some((meta, body_len))
    }

    async fn read_cached_body_fast(
        &self,
        body_path: &Path,
        max_bytes: usize,
        body_len: u64,
    ) -> Option<Vec<u8>> {
        if is_symlink_path(&self.http_cache_dir) {
            return None;
        }
        if body_len > CACHE_OFFLOAD_THRESHOLD as u64 {
            let path = body_path.to_path_buf();
            tokio::task::spawn_blocking(move || read_bounded_cache_file(&path, max_bytes))
                .await
                .ok()
                .flatten()
        } else {
            read_bounded_cache_file(body_path, max_bytes)
        }
    }

    async fn read_cached_body_verified(
        &self,
        body_path: &Path,
        max_bytes: usize,
        body_len: u64,
        expected_sha256: &str,
    ) -> Option<Vec<u8>> {
        if is_symlink_path(&self.http_cache_dir) {
            return None;
        }
        if body_len > CACHE_OFFLOAD_THRESHOLD as u64 {
            let path = body_path.to_path_buf();
            let expected = expected_sha256.to_owned();
            tokio::task::spawn_blocking(move || {
                let bytes = read_bounded_cache_file(&path, max_bytes)?;
                (sha256_hex(&bytes) == expected).then_some(bytes)
            })
            .await
            .ok()
            .flatten()
        } else {
            let bytes = read_bounded_cache_file(body_path, max_bytes)?;
            (sha256_hex(&bytes) == expected_sha256).then_some(bytes)
        }
    }

    async fn write_cache_entry_owned(
        &self,
        url: &str,
        meta_path: &Path,
        body_path: &Path,
        body: Vec<u8>,
        etag: Option<String>,
        last_modified: Option<String>,
    ) -> Vec<u8> {
        if etag.is_none() && last_modified.is_none() && self.cache_ttl_secs == 0 {
            return body;
        }
        if body.len() > CACHE_OFFLOAD_THRESHOLD {
            let http_cache_dir = self.http_cache_dir.clone();
            let url = url.to_string();
            let meta_path = meta_path.to_path_buf();
            let body_path = body_path.to_path_buf();
            let shared_body = Arc::new(body);
            let write_body = Arc::clone(&shared_body);
            let _ = tokio::task::spawn_blocking(move || {
                write_cache_entry_sync(
                    &http_cache_dir,
                    &url,
                    &meta_path,
                    &body_path,
                    &write_body,
                    etag,
                    last_modified,
                );
            })
            .await;
            Arc::try_unwrap(shared_body).unwrap_or_else(|arc| (*arc).clone())
        } else {
            write_cache_entry_sync(
                &self.http_cache_dir,
                url,
                meta_path,
                body_path,
                &body,
                etag,
                last_modified,
            );
            body
        }
    }

    fn write_cache_meta_only(&self, meta_path: &Path, meta: &CacheMeta) {
        write_cache_meta_only_sync(&self.http_cache_dir, meta_path, meta);
    }

    fn record_github_rate_limit(&self, headers: &HeaderMap) {
        let now = unix_secs();
        let until = parse_github_reset_timestamp(headers, now)
            .unwrap_or_else(|| now.saturating_add(GITHUB_DEFAULT_RETRY_SECS));
        let bounded = until.min(now.saturating_add(GITHUB_MAX_BLOCK_SECS));
        self.github_blocked_until
            .fetch_max(bounded, Ordering::Relaxed);
    }
}

enum RawGetOutcome {
    Ok {
        body: Vec<u8>,
        etag: Option<String>,
        last_modified: Option<String>,
    },
    NotModified {
        etag: Option<String>,
        last_modified: Option<String>,
    },
    NotFound,
    ForbiddenOrRateLimited {
        status: StatusCode,
        headers: HeaderMap,
    },
}

fn build_http_client(policy: Policy) -> Result<Client> {
    Client::builder()
        .user_agent(format!("aiup/{AIUP_VERSION}"))
        .gzip(true)
        .https_only(true)
        .redirect(policy)
        .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS))
        .pool_idle_timeout(Duration::from_secs(POOL_IDLE_TIMEOUT_SECS))
        .pool_max_idle_per_host(POOL_MAX_IDLE_PER_HOST)
        .tcp_keepalive(Duration::from_secs(TCP_KEEPALIVE_SECS))
        .http2_adaptive_window(true)
        .build()
        .map_err(|err| AiupError::Http(format!("failed to build HTTP client: {err}")))
}

fn meta_has_validator(meta: &CacheMeta) -> bool {
    meta.etag
        .as_deref()
        .is_some_and(|v| !v.trim().is_empty())
        || meta
            .last_modified
            .as_deref()
            .is_some_and(|v| !v.trim().is_empty())
}

fn write_cache_entry_sync(
    http_cache_dir: &Path,
    url: &str,
    meta_path: &Path,
    body_path: &Path,
    body: &[u8],
    etag: Option<String>,
    last_modified: Option<String>,
) {
    if is_symlink_path(http_cache_dir)
        || is_symlink_path(meta_path)
        || is_symlink_path(body_path)
    {
        return;
    }
    if Paths::ensure_private_dir(http_cache_dir).is_err() {
        return;
    }
    if is_symlink_path(http_cache_dir) {
        return;
    }

    // Publish the body first. Readers verify the digest on conditional revalidation.
    if Paths::write_private_atomic_nosync(body_path, body).is_err() {
        return;
    }

    let meta = CacheMeta {
        url: url.to_string(),
        etag,
        last_modified,
        cached_at_secs: unix_secs(),
        body_sha256: sha256_hex(body),
    };
    write_cache_meta_only_sync(http_cache_dir, meta_path, &meta);
}

fn write_cache_meta_only_sync(http_cache_dir: &Path, meta_path: &Path, meta: &CacheMeta) {
    if is_symlink_path(http_cache_dir) || is_symlink_path(meta_path) {
        return;
    }
    if let Ok(meta_bytes) = serde_json::to_vec(meta) {
        let _ = Paths::write_private_atomic_nosync(meta_path, meta_bytes.as_slice());
    }
}

enum PypiScanState {
    Start,
    ExpectKeyOrEnd,
    InKey {
        escape: bool,
        len: usize,
        matches_info: bool,
    },
    ExpectColon {
        is_target: bool,
    },
    ExpectValue {
        is_target: bool,
    },
    CaptureObject {
        start: usize,
        depth: usize,
        in_string: bool,
        escape: bool,
    },
    SkipContainer {
        depth: usize,
        in_string: bool,
        escape: bool,
    },
    SkipString {
        escape: bool,
    },
    SkipPrimitive,
    ExpectCommaOrEnd,
    Done,
}

struct PypiInfoScanner {
    state: PypiScanState,
}

impl PypiInfoScanner {
    fn new() -> Self {
        Self {
            state: PypiScanState::Start,
        }
    }

    fn feed(&mut self, chunk: &[u8], base_offset: usize) -> Option<(usize, usize)> {
        for (offset, &b) in chunk.iter().enumerate() {
            let pos = base_offset + offset;
            match &mut self.state {
                PypiScanState::Start => {
                    if is_json_ws(b) {
                        continue;
                    }
                    if b == b'{' {
                        self.state = PypiScanState::ExpectKeyOrEnd;
                    } else {
                        self.state = PypiScanState::Done;
                        return None;
                    }
                }
                PypiScanState::ExpectKeyOrEnd => {
                    if is_json_ws(b) {
                        continue;
                    }
                    if b == b'"' {
                        self.state = PypiScanState::InKey {
                            escape: false,
                            len: 0,
                            matches_info: true,
                        };
                    } else {
                        self.state = PypiScanState::Done;
                        return None;
                    }
                }
                PypiScanState::InKey {
                    escape,
                    len,
                    matches_info,
                } => {
                    if *escape {
                        *escape = false;
                        *matches_info = false;
                        *len += 1;
                    } else if b == b'\\' {
                        *escape = true;
                        *matches_info = false;
                    } else if b == b'"' {
                        let is_target = *matches_info && *len == 4;
                        self.state = PypiScanState::ExpectColon { is_target };
                    } else {
                        if !(*matches_info && *len < 4 && b == b"info"[*len]) {
                            *matches_info = false;
                        }
                        *len += 1;
                    }
                }
                PypiScanState::ExpectColon { is_target } => {
                    if is_json_ws(b) {
                        continue;
                    }
                    if b == b':' {
                        let is_target = *is_target;
                        self.state = PypiScanState::ExpectValue { is_target };
                    } else {
                        self.state = PypiScanState::Done;
                        return None;
                    }
                }
                PypiScanState::ExpectValue { is_target } => {
                    if is_json_ws(b) {
                        continue;
                    }
                    let is_target = *is_target;
                    if is_target {
                        if b == b'{' {
                            self.state = PypiScanState::CaptureObject {
                                start: pos,
                                depth: 1,
                                in_string: false,
                                escape: false,
                            };
                        } else {
                            self.state = PypiScanState::Done;
                            return None;
                        }
                    } else if b == b'{' || b == b'[' {
                        self.state = PypiScanState::SkipContainer {
                            depth: 1,
                            in_string: false,
                            escape: false,
                        };
                    } else if b == b'"' {
                        self.state = PypiScanState::SkipString { escape: false };
                    } else {
                        self.state = PypiScanState::SkipPrimitive;
                    }
                }
                PypiScanState::CaptureObject {
                    start,
                    depth,
                    in_string,
                    escape,
                } => {
                    if *in_string {
                        if *escape {
                            *escape = false;
                        } else if b == b'\\' {
                            *escape = true;
                        } else if b == b'"' {
                            *in_string = false;
                        }
                    } else if b == b'"' {
                        *in_string = true;
                    } else if b == b'{' {
                        *depth += 1;
                    } else if b == b'}' {
                        *depth -= 1;
                        if *depth == 0 {
                            let obj_start = *start;
                            self.state = PypiScanState::Done;
                            return Some((obj_start, pos + 1));
                        }
                    }
                }
                PypiScanState::SkipContainer {
                    depth,
                    in_string,
                    escape,
                } => {
                    if *in_string {
                        if *escape {
                            *escape = false;
                        } else if b == b'\\' {
                            *escape = true;
                        } else if b == b'"' {
                            *in_string = false;
                        }
                    } else if b == b'"' {
                        *in_string = true;
                    } else if b == b'{' || b == b'[' {
                        *depth += 1;
                    } else if b == b'}' || b == b']' {
                        *depth -= 1;
                        if *depth == 0 {
                            self.state = PypiScanState::ExpectCommaOrEnd;
                        }
                    }
                }
                PypiScanState::SkipString { escape } => {
                    if *escape {
                        *escape = false;
                    } else if b == b'\\' {
                        *escape = true;
                    } else if b == b'"' {
                        self.state = PypiScanState::ExpectCommaOrEnd;
                    }
                }
                PypiScanState::SkipPrimitive => {
                    if b == b',' {
                        self.state = PypiScanState::ExpectKeyOrEnd;
                    } else if b == b'}' {
                        self.state = PypiScanState::Done;
                        return None;
                    } else if is_json_ws(b) {
                        self.state = PypiScanState::ExpectCommaOrEnd;
                    }
                }
                PypiScanState::ExpectCommaOrEnd => {
                    if is_json_ws(b) {
                        continue;
                    }
                    if b == b',' {
                        self.state = PypiScanState::ExpectKeyOrEnd;
                    } else {
                        self.state = PypiScanState::Done;
                        return None;
                    }
                }
                PypiScanState::Done => return None,
            }
        }
        None
    }
}

fn is_json_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n')
}

pub fn parse_github_owner_repo(url: &str) -> Option<String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Handle SCP-style git URL: git@github.com:owner/repo.git
    let normalized = if let Some(rest) = trimmed
        .strip_prefix("git@github.com:")
        .or_else(|| trimmed.strip_prefix("git@www.github.com:"))
    {
        format!("https://github.com/{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("git+") {
        rest.to_string()
    } else if trimmed
        .get(..11)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("github.com/"))
        || trimmed
            .get(..15)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("www.github.com/"))
    {
        format!("https://{trimmed}")
    } else {
        trimmed.to_string()
    };

    let parsed = Url::parse(&normalized).ok()?;
    let host = normalized_host(&parsed)?;
    if host != "github.com" && host != "www.github.com" {
        return None;
    }

    let mut segments = parsed.path_segments()?.filter(|s| !s.is_empty());
    let owner = segments.next()?;
    let raw_repo = segments.next()?;
    let repo = raw_repo.strip_suffix(".git").unwrap_or(raw_repo);

    if !is_valid_github_segment(owner) || !is_valid_github_segment(repo) {
        return None;
    }

    Some(format!("{owner}/{repo}"))
}

fn split_valid_owner_repo(owner_repo: &str) -> Option<(&str, &str)> {
    let trimmed = owner_repo.trim().trim_matches('/');
    let (owner, raw_repo) = trimmed.split_once('/')?;
    if raw_repo.contains('/') {
        return None;
    }
    let repo = raw_repo.strip_suffix(".git").unwrap_or(raw_repo);
    if !is_valid_github_segment(owner) || !is_valid_github_segment(repo) {
        return None;
    }
    Some((owner, repo))
}

fn is_valid_github_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn has_userinfo(url: &Url) -> bool {
    !url.username().is_empty() || url.password().is_some()
}

fn parse_https_url(url: &str) -> Result<Url> {
    let parsed = Url::parse(url)
        .map_err(|err| AiupError::Http(format!("invalid URL '{url}': {err}")))?;
    if parsed.scheme() != "https" {
        return Err(AiupError::Http(format!("refused non-https URL: {url}")));
    }
    if has_userinfo(&parsed) {
        return Err(AiupError::Http("refused URL with userinfo".to_string()));
    }
    if parsed.host_str().is_none() {
        return Err(AiupError::Http(format!("URL has no host: {url}")));
    }
    Ok(parsed)
}

fn normalized_host(url: &Url) -> Option<String> {
    let host = url.host_str()?.trim_end_matches('.');
    if host.is_empty() {
        None
    } else {
        Some(host.to_ascii_lowercase())
    }
}

fn download_host_allowed(
    initial_host: &str,
    previous_host: &str,
    next_url: &Url,
    next_host: &str,
    allowed_hosts: &[&str],
) -> bool {
    if next_url.scheme() != "https" || next_url.port().is_some() || has_userinfo(next_url) {
        return false;
    }
    (allowed_hosts.is_empty() && next_host == initial_host)
        || allowed_hosts
            .iter()
            .any(|rule| host_matches_rule(next_host, rule))
        || (GITHUB_RELEASE_CDN_HOSTS.contains(&next_host)
            && (matches!(previous_host, "github.com" | "api.github.com")
                || matches!(initial_host, "github.com" | "api.github.com")))
}

fn host_matches_rule(host: &str, rule: &str) -> bool {
    let rule = rule.trim().trim_end_matches('.');
    let suffix = rule.strip_prefix("*.").or_else(|| rule.strip_prefix('.'));
    let domain = suffix.unwrap_or(rule).to_ascii_lowercase();
    !domain.is_empty()
        && (host == domain
            || (suffix.is_some()
                && host
                    .strip_suffix(domain.as_str())
                    .is_some_and(|prefix| prefix.ends_with('.'))))
}

fn map_reqwest_error(url: &str, err: reqwest::Error) -> AiupError {
    if err.is_timeout() {
        AiupError::Timeout(format!("HTTP request timed out for {url}: {err}"))
    } else {
        AiupError::Http(format!("HTTP request failed for {url}: {err}"))
    }
}

fn header_string(headers: &HeaderMap, name: &HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn github_token_from_env() -> Option<String> {
    for key in ["GITHUB_TOKEN", "GH_TOKEN"] {
        if let Ok(value) = std::env::var(key) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn is_github_rate_limit_response(status: StatusCode, headers: &HeaderMap) -> bool {
    if status == StatusCode::TOO_MANY_REQUESTS {
        return true;
    }
    if status != StatusCode::FORBIDDEN {
        return false;
    }
    let remaining_zero = headers
        .get("x-ratelimit-remaining")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim() == "0")
        .unwrap_or(false);
    remaining_zero || headers.contains_key(RETRY_AFTER)
}

fn parse_github_reset_timestamp(headers: &HeaderMap, now: u64) -> Option<u64> {
    if let Some(reset_secs) = headers
        .get("x-ratelimit-reset")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
    {
        if reset_secs > now {
            return Some(reset_secs);
        }
    }

    if let Some(retry_after_secs) = headers
        .get(RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
    {
        if retry_after_secs > 0 {
            return Some(now.saturating_add(retry_after_secs));
        }
    }

    None
}

fn is_symlink_path(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(false)
}

fn read_bounded_cache_file(path: &Path, limit: usize) -> Option<Vec<u8>> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > limit as u64 {
        return None;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return None;
        }
    }
    let mut bytes = Vec::new();
    file.take((limit as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() <= limit).then_some(bytes)
}

fn create_private_temp_file(parent_dir: &Path) -> Result<(PathBuf, fs::File)> {
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp_path = parent_dir.join(format!(".aiup-dl-{pid}-{seq}.tmp"));

        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            opts.mode(0o600);
        }

        match opts.open(&temp_path) {
            Ok(file) => return Ok((temp_path, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err.into()),
        }
    }

    Err(AiupError::Other(format!(
        "failed to create temporary download file in {}",
        parent_dir.display()
    )))
}

fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex_lower(&hasher.finalize())
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn clean_nonempty(value: Option<String>) -> Option<String> {
    value
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn trim_v_prefix(raw: &str) -> String {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2
        && matches!(bytes[0], b'v' | b'V')
        && bytes[1].is_ascii_digit()
    {
        trimmed[1..].to_string()
    } else {
        trimmed.to_string()
    }
}

fn has_dot_segments(path: &str) -> bool {
    path.split('/').any(|seg| seg == "." || seg == "..")
}

fn is_valid_npm_package_name(pkg: &str) -> bool {
    if pkg.is_empty() || has_dot_segments(pkg) {
        return false;
    }
    if let Some(rest) = pkg.strip_prefix('@') {
        match rest.split_once('/') {
            Some((scope, name)) => !scope.is_empty() && !name.is_empty() && !name.contains('/'),
            None => false,
        }
    } else {
        !pkg.contains('/')
    }
}

fn encode_npm_package(pkg: &str) -> String {
    percent_encode_with_safe(pkg, |b| {
        b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'@' | b'/')
    })
}

fn percent_encode_component(input: &str) -> String {
    percent_encode_with_safe(input, |b| {
        b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~')
    })
}

fn percent_encode_with_safe<F>(input: &str, is_safe: F) -> String
where
    F: Fn(u8) -> bool,
{
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if is_safe(b) {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

fn escape_go_module_path(module: &str) -> String {
    let mut case_escaped = String::with_capacity(module.len() + 8);
    for ch in module.chars() {
        if ch.is_ascii_uppercase() {
            case_escaped.push('!');
            case_escaped.push(ch.to_ascii_lowercase());
        } else {
            case_escaped.push(ch);
        }
    }
    percent_encode_with_safe(&case_escaped, |b| {
        b.is_ascii_alphanumeric() || matches!(b, b'/' | b'!' | b'.' | b'-' | b'_' | b'~')
    })
}

fn go_public_proxy_allowed(module: &str) -> bool {
    if let Ok(goproxy) = std::env::var("GOPROXY") {
        let trimmed = goproxy.trim();
        if !trimmed.is_empty() {
            let first = trimmed
                .split([',', '|'])
                .next()
                .map(str::trim)
                .unwrap_or("");
            if first.eq_ignore_ascii_case("off") || first.eq_ignore_ascii_case("direct") {
                return false;
            }
            if !first.is_empty() {
                let is_public = Url::parse(first)
                    .ok()
                    .and_then(|u| normalized_host(&u))
                    .map(|h| h == "proxy.golang.org")
                    .unwrap_or_else(|| first.eq_ignore_ascii_case("proxy.golang.org"));
                if !is_public {
                    return false;
                }
            }
        }
    }

    for key in ["GOPRIVATE", "GONOPROXY"] {
        if let Ok(patterns) = std::env::var(key) {
            if matches_go_private_patterns(&patterns, module) {
                return false;
            }
        }
    }

    true
}

fn matches_go_private_patterns(patterns: &str, module: &str) -> bool {
    let mod_segs: Vec<&str> = module.split('/').collect();
    for raw in patterns.split(',') {
        let pattern = raw.trim().trim_end_matches('/');
        if pattern.is_empty() {
            continue;
        }
        let pat_segs: Vec<&str> = pattern.split('/').collect();
        if mod_segs.len() < pat_segs.len() {
            continue;
        }
        let all_match = pat_segs
            .iter()
            .zip(mod_segs.iter())
            .all(|(p, m)| glob_match_segment(p, m));
        if all_match {
            return true;
        }
    }
    false
}

enum GlobToken {
    Star,
    Any,
    Literal(char),
    Class {
        negated: bool,
        items: Vec<ClassItem>,
    },
}

enum ClassItem {
    Single(char),
    Range(char, char),
}

impl GlobToken {
    fn matches_char(&self, ch: char) -> bool {
        match self {
            GlobToken::Star => true,
            GlobToken::Any => true,
            GlobToken::Literal(expected) => ch == *expected,
            GlobToken::Class { negated, items } => {
                let hit = items.iter().any(|item| match item {
                    ClassItem::Single(c) => ch == *c,
                    ClassItem::Range(lo, hi) => ch >= *lo && ch <= *hi,
                });
                if *negated { !hit } else { hit }
            }
        }
    }
}

fn parse_glob_tokens(pattern: &str) -> Option<Vec<GlobToken>> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut tokens = Vec::with_capacity(chars.len());
    let mut i = 0;

    while i < chars.len() {
        match chars[i] {
            '*' => {
                tokens.push(GlobToken::Star);
                i += 1;
            }
            '?' => {
                tokens.push(GlobToken::Any);
                i += 1;
            }
            '\\' => {
                i += 1;
                let escaped = *chars.get(i)?;
                tokens.push(GlobToken::Literal(escaped));
                i += 1;
            }
            '[' => {
                i += 1;
                let negated = matches!(chars.get(i), Some('^' | '!'));
                if negated {
                    i += 1;
                }
                let mut items = Vec::new();
                let mut closed = false;
                while i < chars.len() {
                    if chars[i] == ']' && !items.is_empty() {
                        i += 1;
                        closed = true;
                        break;
                    }
                    let lo = if chars[i] == '\\' {
                        i += 1;
                        let c = *chars.get(i)?;
                        i += 1;
                        c
                    } else {
                        let c = chars[i];
                        i += 1;
                        c
                    };
                    if chars.get(i) == Some(&'-')
                        && chars.get(i + 1).is_some()
                        && chars.get(i + 1) != Some(&']')
                    {
                        i += 1;
                        let hi = if chars[i] == '\\' {
                            i += 1;
                            let c = *chars.get(i)?;
                            i += 1;
                            c
                        } else {
                            let c = chars[i];
                            i += 1;
                            c
                        };
                        if lo > hi {
                            return None;
                        }
                        items.push(ClassItem::Range(lo, hi));
                    } else {
                        items.push(ClassItem::Single(lo));
                    }
                }
                if !closed {
                    return None;
                }
                tokens.push(GlobToken::Class { negated, items });
            }
            other => {
                tokens.push(GlobToken::Literal(other));
                i += 1;
            }
        }
    }

    Some(tokens)
}

fn glob_match_segment(pattern: &str, text: &str) -> bool {
    let Some(tokens) = parse_glob_tokens(pattern) else {
        return false;
    };
    let text_chars: Vec<char> = text.chars().collect();
    let n = text_chars.len();
    let mut dp = vec![false; n + 1];
    dp[0] = true;

    for token in &tokens {
        match token {
            GlobToken::Star => {
                for j in 1..=n {
                    if dp[j - 1] {
                        dp[j] = true;
                    }
                }
            }
            _ => {
                let mut next = vec![false; n + 1];
                for j in 0..n {
                    if dp[j] && token.matches_char(text_chars[j]) {
                        next[j + 1] = true;
                    }
                }
                dp = next;
            }
        }
    }

    dp[n]
}
