//! Signed release discovery and atomic replacement of the running executable.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ed25519_dalek::{Signature, VerifyingKey};
use reqwest::header::LOCATION;
use reqwest::redirect::Policy;
use reqwest::{Client, StatusCode, Url};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::config::Config;
use crate::error::{AiupError, Result};
use crate::net::NetClient;
use crate::paths::Paths;
use crate::timeutil::random_hex;
use crate::versions::version_is_greater;

use super::cleanup::PidLock;

pub const ED25519_PUBLIC_KEY_HEX: &str = "f391b2f036c232600a13ab78255982e7a26b30e2bd919f895cf995e89ab1f6a0";
const RELEASE_URL: &str = "https://github.com/travisjneuman/aiup/releases/latest/download/release-v2.json";
const MAX_METADATA_BYTES: usize = 256 * 1024;
const MAX_ARCHIVE_BYTES: usize = 64 * 1024 * 1024;
const MAX_BINARY_BYTES: u64 = 64 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const CONNECT_TIMEOUT_SECS: u64 = 10;

#[derive(Deserialize)]
struct Release {
    version: String,
}

pub async fn run_self_update(config: &Config, paths: &Paths, check_only: bool) -> Result<String> {
    let root = Url::parse(config.release_url.as_deref().unwrap_or(RELEASE_URL))
        .map_err(|err| AiupError::Config(format!("Invalid release URL. {err}")))?;
    if root.scheme() != "https" || root.host_str().is_none() || root.port().is_some() || !root.username().is_empty()
        || root.password().is_some() || root.query().is_some() || root.fragment().is_some()
    {
        return Err(AiupError::Config("Use an HTTPS release manifest URL on port 443 without credentials, a query, or a fragment.".into()));
    }
    let key_bytes = decode_hex::<32>(ED25519_PUBLIC_KEY_HEX)
        .filter(|key| key.iter().any(|&byte| byte != 0))
        .ok_or_else(|| AiupError::Config("This build has no release verification key.".into()))?;
    let key = VerifyingKey::from_bytes(&key_bytes)
        .map_err(|_| AiupError::Other("Invalid release verification key.".into()))?;
    let initial_host = normalized_host(&root)
        .ok_or_else(|| AiupError::Config("Release URL has no host.".into()))?;
    let allowed: Vec<&str> = if initial_host == "github.com" {
        vec![
            "github.com",
            "release-assets.githubusercontent.com",
            "objects.githubusercontent.com",
        ]
    } else {
        vec![initial_host.as_str()]
    };
    let client = build_release_client()?;
    let timeout = config.run_provider_timeout.max(1);
    let manifest_name = final_path_segment(&root)
        .filter(|name| !name.is_empty())
        .unwrap_or("release-v2.json");
    let (manifest, pinned_root) = fetch_release_bytes(
        &client,
        &root,
        &allowed,
        timeout,
        MAX_METADATA_BYTES,
        Some(manifest_name),
    ).await?;
    let sums_url = asset_url(&pinned_root, "SHA256SUMS")?;
    let signature_url = asset_url(&pinned_root, "SHA256SUMS.sig")?;
    let ((sums, _), (signature, _)) = tokio::try_join!(
        fetch_release_bytes(&client, &sums_url, &allowed, timeout, MAX_METADATA_BYTES, None),
        fetch_release_bytes(&client, &signature_url, &allowed, timeout, 1024, None),
    )?;
    let signature = parse_signature(&signature)?;
    key.verify_strict(&sums, &signature)
        .map_err(|_| AiupError::Other("Release checksum signature verification failed.".into()))?;
    let sums = std::str::from_utf8(&sums)
        .map_err(|_| AiupError::Other("Release checksums must be UTF-8.".into()))?;
    // The signed list also binds the version to the archive selection and prevents
    // reusing an older signed archive with an unsigned manifest claiming a newer version.
    let manifest_hash = hash_for(sums, "release-v2.json")?;
    if hex_digest(Sha256::digest(&manifest).as_slice()) != manifest_hash {
        return Err(AiupError::Other("Release manifest checksum verification failed.".into()));
    }
    let release: Release = serde_json::from_slice(&manifest)?;
    let version = release.version.trim_start_matches('v');
    if !version.as_bytes().first().is_some_and(u8::is_ascii_digit) || version.len() > 64
        || !version.bytes().all(|byte| byte.is_ascii_alphanumeric() || b".-+".contains(&byte))
    {
        return Err(AiupError::Other("Invalid release version.".into()));
    }
    let current = if version.len() >= 5 && version.as_bytes()[4] == b'.' {
        crate::AIUP_VERSION
    } else {
        env!("CARGO_PKG_VERSION")
    };
    if !version_is_greater(version, current) {
        return Ok(format!("aiup {current} is current.\n"));
    }
    let archive_name = archive_name()?;
    let expected_hash = hash_for(sums, &archive_name)?;
    if check_only {
        return Ok(format!("Signed aiup release {version} is available.\n"));
    }
    let executable = std::env::current_exe()?.canonicalize()?;
    let parent = executable.parent().ok_or_else(|| AiupError::Other("Cannot locate the executable directory.".into()))?;
    let lock_file = parent.join(".aiup-selfupdate.lock");
    let _lock = PidLock::open(lock_file)?;
    let stage = Stage::create(parent)?;
    let archive = stage.0.join(&archive_name);
    let archive_url = asset_url(&pinned_root, &archive_name)?;
    let net = NetClient::new(config, paths)?;
    let digest = net.download_to_file(archive_url.as_str(), &archive, &allowed, timeout, MAX_ARCHIVE_BYTES).await?;
    if !digest.eq_ignore_ascii_case(&expected_hash) {
        return Err(AiupError::Other("Release archive checksum verification failed.".into()));
    }
    let candidate = stage.0.join(if cfg!(windows) { "aiup.exe" } else { "aiup" });
    extract(&archive, &candidate)?;
    replace(&executable, &candidate)?;
    Ok(format!("Updated aiup to {version}.\n"))
}

fn asset_url(root: &Url, name: &str) -> Result<Url> {
    root.join(name).map_err(|err| AiupError::Config(format!("Invalid release asset URL. {err}")))
}

fn build_release_client() -> Result<Client> {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    Client::builder()
        .user_agent(format!("aiup/{}", crate::AIUP_VERSION))
        .gzip(true)
        .https_only(true)
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS))
        .build()
        .map_err(|err| AiupError::Http(format!("failed to build HTTP client: {err}")))
}

async fn fetch_release_bytes(
    client: &Client,
    url: &Url,
    allowed_hosts: &[&str],
    timeout_secs: u64,
    max_bytes: usize,
    pin_file_name: Option<&str>,
) -> Result<(Vec<u8>, Url)> {
    let initial_host = normalized_host(url)
        .ok_or_else(|| AiupError::Http(format!("URL has no host: {url}")))?;
    if !allowed_hosts.iter().any(|host| *host == initial_host) {
        return Err(AiupError::Http(format!(
            "refused release request to untrusted host {initial_host}"
        )));
    }

    let effective_timeout = timeout_secs.max(1);
    let timeout = Duration::from_secs(effective_timeout);
    let start = Instant::now();
    let mut current_url = url.clone();
    let mut pinned_url = url.clone();
    let mut hops = 0usize;

    let mut resp = loop {
        let remaining = timeout
            .checked_sub(start.elapsed())
            .filter(|remaining| !remaining.is_zero())
            .ok_or_else(|| {
                AiupError::Timeout(format!(
                    "release request timed out after {effective_timeout}s for {url}"
                ))
            })?;

        let response = client
            .get(current_url.clone())
            .timeout(remaining)
            .send()
            .await
            .map_err(|err| map_release_http_error(url, err.without_url()))?;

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
                "too many release redirects for {url}"
            )));
        }

        let location = response
            .headers()
            .get(LOCATION)
            .and_then(|header| header.to_str().ok())
            .ok_or_else(|| {
                AiupError::Http(format!("invalid release redirect location for {url}"))
            })?;
        let next_url = current_url.join(location).map_err(|err| {
            AiupError::Http(format!("invalid release redirect for {url}: {err}"))
        })?;
        if next_url.scheme() != "https"
            || next_url.port().is_some()
            || !next_url.username().is_empty()
            || next_url.password().is_some()
        {
            return Err(AiupError::Http(format!(
                "refused unsafe release redirect for {url}"
            )));
        }
        let next_host = normalized_host(&next_url).ok_or_else(|| {
            AiupError::Http(format!("release redirect has no host for {url}"))
        })?;
        if !allowed_hosts.iter().any(|host| *host == next_host) {
            return Err(AiupError::Http(format!(
                "refused release redirect to untrusted host {next_host}"
            )));
        }
        if let Some(expected_name) = pin_file_name {
            if next_host == initial_host
                && next_url.port_or_known_default() == url.port_or_known_default()
                && next_url.query().is_none()
                && next_url.fragment().is_none()
                && final_path_segment(&next_url) == Some(expected_name)
            {
                pinned_url = next_url.clone();
            }
        }

        current_url = next_url;
        hops += 1;
    };

    let status = resp.status();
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

    let initial_cap = resp
        .content_length()
        .and_then(|len| usize::try_from(len).ok())
        .map(|len| len.min(max_bytes).min(64 * 1024))
        .unwrap_or(0);
    let mut body = Vec::with_capacity(initial_cap);
    loop {
        let remaining = timeout
            .checked_sub(start.elapsed())
            .filter(|remaining| !remaining.is_zero())
            .ok_or_else(|| {
                AiupError::Timeout(format!(
                    "release response timed out after {effective_timeout}s for {url}"
                ))
            })?;
        let next_chunk = tokio::time::timeout(remaining, resp.chunk())
            .await
            .map_err(|_| {
                AiupError::Timeout(format!(
                    "release response timed out after {effective_timeout}s for {url}"
                ))
            })?
            .map_err(|err| map_release_http_error(url, err.without_url()))?;
        let Some(chunk) = next_chunk else { break; };
        let slice = &chunk[..];
        if body.len().saturating_add(slice.len()) > max_bytes {
            return Err(AiupError::Http(format!(
                "response for {url} exceeded max size of {max_bytes} bytes"
            )));
        }
        body.extend_from_slice(slice);
    }

    Ok((body, pinned_url))
}

fn normalized_host(url: &Url) -> Option<String> {
    let host = url.host_str()?.trim_end_matches('.');
    if host.is_empty() {
        None
    } else {
        Some(host.to_ascii_lowercase())
    }
}

fn final_path_segment(url: &Url) -> Option<&str> {
    url.path_segments()?.next_back()
}

fn map_release_http_error(url: &Url, err: reqwest::Error) -> AiupError {
    if err.is_timeout() {
        AiupError::Timeout(format!("HTTP request timed out for {url}: {err}"))
    } else {
        AiupError::Http(format!("HTTP request failed for {url}: {err}"))
    }
}

fn archive_name() -> Result<String> {
    let arch = std::env::consts::ARCH;
    let target = match (std::env::consts::OS, arch) {
        ("macos", "aarch64" | "x86_64") => format!("{arch}-apple-darwin.tar.gz"),
        ("windows", "aarch64" | "x86_64") => format!("{arch}-pc-windows-msvc.zip"),
        ("linux", "aarch64" | "x86_64" | "riscv64") => {
            let env = if cfg!(target_env = "musl") { "musl" } else { "gnu" };
            format!("{arch}-unknown-linux-{env}.tar.gz")
        }
        ("linux", "arm") => {
            let env = if cfg!(target_env = "musl") { "musleabihf" } else { "gnueabihf" };
            format!("armv7-unknown-linux-{env}.tar.gz")
        }
        (os, _) => return Err(AiupError::PlatformUnsupported(format!("No signed aiup archive for {os} {arch}."))),
    };
    Ok(format!("aiup-{target}"))
}

fn decode_hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != N * 2 || !text.is_ascii() { return None; }
    let mut bytes = [0; N];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(bytes)
}

fn hex_digest(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes { let _ = write!(output, "{byte:02x}"); }
    output
}

fn hash_for(sums: &str, name: &str) -> Result<String> {
    let mut matches = sums.lines().filter_map(|line| {
        let (hash, asset) = line.split_once(' ')?;
        (asset.trim_start().trim_start_matches('*') == name).then_some(hash)
    });
    let hash = matches.next()
        .filter(|hash| decode_hex::<32>(hash).is_some() && matches.next().is_none());
    hash.map(str::to_ascii_lowercase).ok_or_else(|| {
        AiupError::Other(format!("Expected one valid signed checksum for {name}."))
    })
}

fn parse_signature(bytes: &[u8]) -> Result<Signature> {
    if let Ok(signature) = Signature::from_slice(bytes) { return Ok(signature); }
    let decoded = std::str::from_utf8(bytes).ok().and_then(|text| decode_hex::<64>(text.trim()));
    decoded.map(|raw| Signature::from_bytes(&raw))
        .ok_or_else(|| AiupError::Other("Release signature must contain 64 raw bytes or 128 hex characters.".into()))
}

struct Stage(PathBuf);

impl Stage {
    fn create(parent: &Path) -> Result<Self> {
        let path = parent.join(format!(".aiup-update-{}", random_hex(8)));
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new().mode(crate::paths::PRIVATE_DIR_MODE).create(&path)?;
        }
        #[cfg(not(unix))]
        fs::create_dir(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Stage {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
}

fn copy_binary(mut reader: impl Read, dest: &Path, expected_bytes: u64) -> Result<()> {
    if expected_bytes == 0 || expected_bytes > MAX_BINARY_BYTES {
        return Err(AiupError::Other("Invalid release binary size.".into()));
    }
    let mut file = super::history::private_new_file(dest)?;
    let copied = io::copy(&mut reader.by_ref().take(MAX_BINARY_BYTES + 1), &mut file)?;
    if copied != expected_bytes {
        return Err(AiupError::Other("Release binary size verification failed.".into()));
    }
    file.flush()?;
    file.sync_all()?;
    Ok(())
}

#[cfg(unix)]
fn extract(archive: &Path, dest: &Path) -> Result<()> {
    use std::ffi::OsStr;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Component;

    let reader = flate2::read::GzDecoder::new(File::open(archive)?);
    let mut tar = tar::Archive::new(reader.take(MAX_BINARY_BYTES + 1024 * 1024));
    let mut found = false;
    for entry in tar.entries()? {
        let mut entry = entry?;
        let path = entry.path()?;
        if path.file_name() != Some(OsStr::new("aiup")) { continue; }
        if found || !entry.header().entry_type().is_file()
            || !path.components().all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
        {
            return Err(AiupError::Other("Invalid aiup entry in the release archive.".into()));
        }
        let size = entry.size();
        copy_binary(&mut entry, dest, size)?;
        found = true;
    }
    if !found { return Err(AiupError::Other("Release archive does not contain aiup.".into())); }
    fs::set_permissions(dest, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

#[cfg(windows)]
fn extract(archive: &Path, dest: &Path) -> Result<()> {
    use std::ffi::OsStr;

    let mut zip = zip::ZipArchive::new(File::open(archive)?)
        .map_err(|err| AiupError::Other(format!("Invalid release ZIP archive. {err}")))?;
    let mut found = false;
    for index in 0..zip.len() {
        let mut entry = zip.by_index(index)
            .map_err(|err| AiupError::Other(format!("Invalid release ZIP entry. {err}")))?;
        let Some(path) = entry.enclosed_name() else { continue };
        if path.file_name() != Some(OsStr::new("aiup.exe")) { continue; }
        if found || !entry.is_file() || entry.unix_mode().is_some_and(|mode| mode & 0o170000 == 0o120000) {
            return Err(AiupError::Other("Invalid aiup.exe entry in the release ZIP archive.".into()));
        }
        let size = entry.size();
        copy_binary(&mut entry, dest, size)?;
        found = true;
    }
    if !found { return Err(AiupError::Other("Release ZIP archive does not contain aiup.exe.".into())); }
    Ok(())
}

#[cfg(unix)]
fn replace(executable: &Path, candidate: &Path) -> Result<()> {
    fs::rename(candidate, executable)?;
    Ok(())
}

#[cfg(windows)]
fn replace(executable: &Path, candidate: &Path) -> Result<()> {
    let old = executable.with_extension("exe.old");
    if fs::symlink_metadata(&old).is_ok() {
        return Err(AiupError::Other("A previous aiup.exe.old is still present. Close other aiup processes and retry.".into()));
    }
    fs::rename(executable, &old)?;
    if let Err(error) = fs::rename(candidate, executable) {
        return match fs::rename(&old, executable) {
            Ok(()) => Err(error.into()),
            Err(restore) => Err(AiupError::Other(format!(
                "Could not install the new executable ({error}) or restore the previous one ({restore}). The previous binary is at {}.",
                old.display()
            ))),
        };
    }
    Ok(())
}

pub fn cleanup_old_windows_binary() {
    #[cfg(windows)]
    if let Ok(executable) = std::env::current_exe() {
        if executable.extension().is_some_and(|extension| extension.eq_ignore_ascii_case("exe")) {
            let old = executable.with_extension("exe.old");
            if fs::symlink_metadata(&old).is_ok_and(|meta| meta.is_file()) {
                let _ = fs::remove_file(old);
            }
        }
    }
}
