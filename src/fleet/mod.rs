//! Host selection and fleet coordination.

mod protocol;
mod runner;

pub use protocol::*;
pub use runner::*;

use std::collections::HashSet;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::config::Config;
use crate::error::{AiupError, Result};
use crate::model::PlatformKind;
use crate::paths::Paths;
use crate::platform::{self, proc::run_read};

const MAX_HOSTS: usize = 64;
const MAX_HOST_FILE: u64 = 64 * 1024;
const SSH_RESOLVE_CONCURRENCY: usize = 8;

#[derive(Debug, Clone, Default)]
pub struct FleetOptions {
    pub subcommand: String,
    pub passthrough_args: Vec<String>,
    pub only: Vec<String>,
    pub exclude: Vec<String>,
    pub dry_run: bool,
    pub force: bool,
    pub show_unchanged: bool,
    pub verbose: bool,
    pub refresh: bool,
    pub no_sudo: bool,
    pub plain: bool,
    pub yes: bool,
}

mod arc_lines {
    use std::sync::Arc;

    use serde::ser::SerializeSeq;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(
        lines: &Arc<Vec<Arc<str>>>,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut seq = serializer.serialize_seq(Some(lines.len()))?;
        for line in lines.iter() {
            seq.serialize_element::<str>(line)?;
        }
        seq.end()
    }

    pub fn deserialize<'de, D>(
        deserializer: D,
    ) -> std::result::Result<Arc<Vec<Arc<str>>>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = Vec::<String>::deserialize(deserializer)?;
        Ok(Arc::new(raw.into_iter().map(Arc::<str>::from).collect()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FleetHostPhase {
    Connecting,
    Running,
    Waiting,
    Reconnecting,
    Done,
    Failed,
    CouldNotConnect,
    DisconnectedActive,
}

impl FleetHostPhase {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Done
                | Self::Failed
                | Self::CouldNotConnect
                | Self::DisconnectedActive
        )
    }

    pub fn is_active(self) -> bool {
        !self.is_terminal()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FleetHostState {
    pub host: String,
    pub is_local: bool,
    pub run_id: String,
    pub phase: FleetHostPhase,
    pub current_tool: String,
    pub idx: usize,
    pub total: usize,
    pub elapsed_secs: u64,
    pub updated: usize,
    pub warnings: usize,
    pub failed: usize,
    pub deferred: usize,
    pub reconnected: bool,
    pub reboot_needed: bool,
    pub deferred_reasons: Vec<String>,
    #[serde(with = "arc_lines")]
    pub log_lines: Arc<Vec<Arc<str>>>,
    pub summary_note: String,
    pub exit_code: Option<i32>,
}

fn valid_host(host: &str) -> bool {
    if host == "::1" {
        return true;
    }
    let valid_start = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    host.len() <= 253
        && host.bytes().next().is_some_and(valid_start)
        && host.bytes().filter(|byte| *byte == b'@').count() <= 1
        && host.rsplit('@').next().and_then(|name| name.bytes().next()).is_some_and(valid_start)
        && host.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"._@-".contains(&byte))
}

fn check_host(host: &str) -> Result<()> {
    if !valid_host(host) {
        return Err(AiupError::Usage("expected an SSH host name or alias".to_owned()));
    }
    Ok(())
}

fn entry(line: &str) -> &str {
    line.split('#').next().unwrap_or("").trim()
}

fn read_host_file(path: &Path) -> Result<String> {
    let mut text = String::new();
    match protocol::open_regular(path) {
        Ok(file) => {
            file.take(MAX_HOST_FILE + 1).read_to_string(&mut text)?;
            if text.len() as u64 > MAX_HOST_FILE {
                return Err(AiupError::Usage("fleet host file exceeds 64 KiB".to_owned()));
            }
        }
        Err(AiupError::Io(err)) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    Ok(text)
}

pub fn list_hosts(cfg: &Config, paths: &Paths) -> Result<Vec<String>> {
    let file = paths.fleet_hosts_file(cfg);
    let text = read_host_file(&file)?;
    let mut seen = HashSet::new();
    let mut hosts = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let host = entry(line);
        if host.is_empty() {
            continue;
        }
        if !valid_host(host) {
            eprintln!("aiup: skipping fleet list line {}: expected an SSH host", index + 1);
            continue;
        }
        if seen.insert(host.to_ascii_lowercase()) {
            hosts.push(host.to_owned());
        }
    }
    if hosts.len() > MAX_HOSTS {
        return Err(AiupError::Usage(format!("the fleet list holds at most {MAX_HOSTS} hosts")));
    }
    Ok(hosts)
}

pub fn add_host(cfg: &Config, paths: &Paths, host: &str) -> Result<bool> {
    let host = host.trim();
    check_host(host)?;
    let file = paths.fleet_hosts_file(cfg);
    let mut text = read_host_file(&file)?;
    let names: HashSet<_> = text.lines().map(entry).filter(|name| valid_host(name))
        .map(str::to_ascii_lowercase).collect();
    if names.contains(&host.to_ascii_lowercase()) {
        return Ok(false);
    }
    if names.len() >= MAX_HOSTS {
        return Err(AiupError::Usage(format!("the fleet list holds at most {MAX_HOSTS} hosts")));
    }
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(host);
    text.push('\n');
    if text.len() as u64 > MAX_HOST_FILE {
        return Err(AiupError::Usage("fleet host file exceeds 64 KiB".to_owned()));
    }
    Paths::write_private_atomic(&file, text.as_bytes())?;
    Ok(true)
}

pub fn remove_host(cfg: &Config, paths: &Paths, host: &str) -> Result<bool> {
    let host = host.trim();
    check_host(host)?;
    let file = paths.fleet_hosts_file(cfg);
    let text = read_host_file(&file)?;
    let kept: String = text.split_inclusive('\n')
        .filter(|line| !entry(line).eq_ignore_ascii_case(host)).collect();
    if kept.len() == text.len() {
        return Ok(false);
    }
    Paths::write_private_atomic(&file, kept.as_bytes())?;
    Ok(true)
}

fn tailscale_exe() -> Option<PathBuf> {
    if let Some(found) = platform::which("tailscale") {
        return Some(found);
    }
    let path = match PlatformKind::current() {
        PlatformKind::MacOs => PathBuf::from("/Applications/Tailscale.app/Contents/MacOS/Tailscale"),
        PlatformKind::Windows => std::env::var_os("ProgramFiles")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"))
            .join(r"Tailscale\tailscale.exe"),
        PlatformKind::Linux => return None,
    };
    path.is_file().then_some(path)
}

async fn tailscale_status() -> Result<Value> {
    let exe = tailscale_exe().ok_or_else(|| AiupError::Other("Tailscale CLI was not found".to_owned()))?;
    let output = run_read(&exe.to_string_lossy(), &["status", "--json"], 15, 4 * 1024 * 1024).await?;
    if output.exit_code != 0 {
        return Err(AiupError::Other("could not read Tailscale status".to_owned()));
    }
    Ok(serde_json::from_str(&output.stdout)?)
}

fn has_tags(node: &Value) -> bool {
    node.get("Tags").and_then(Value::as_array).is_some_and(|tags| !tags.is_empty())
}

fn node_names(node: &Value) -> impl Iterator<Item = &str> {
    ["DNSName", "HostName"].into_iter().filter_map(move |key| node.get(key)?.as_str())
}

pub async fn discover_tailscale_hosts(all_owners: bool) -> Result<Vec<String>> {
    let status = tailscale_status().await?;
    if let Some(state) = status["BackendState"].as_str() {
        if !state.eq_ignore_ascii_case("running") {
            return Err(AiupError::Other(format!("Tailscale is not running ({state})")));
        }
    }
    let this = &status["Self"];
    let own_user = this.get("UserID").filter(|id| {
        !id.is_null()
            && id.as_u64() != Some(0)
            && id.as_i64() != Some(0)
            && id.as_str() != Some("")
    });
    let hostname = local_hostname().await;
    let local_names = build_local_names(&hostname, Some(&status));
    let mut hosts = Vec::new();
    if let Some(peers) = status["Peer"].as_object() {
        for peer in peers.values() {
            let same_node = this["ID"].as_str().filter(|id| !id.is_empty())
                .is_some_and(|id| peer["ID"].as_str() == Some(id));
            let mine = own_user.is_some()
                && own_user == peer.get("UserID")
                && !has_tags(this)
                && !has_tags(peer)
                && peer["ShareeNode"].as_bool() != Some(true);
            if same_node || (!all_owners && !mine)
                || peer["Online"].as_bool() != Some(true)
                || peer["OS"].as_str().and_then(PlatformKind::from_str_opt).is_none()
            {
                continue;
            }
            if let Some(host) = node_names(peer).map(short_name).find(|name| valid_host(name)) {
                if !local_names.matches(host) {
                    hosts.push(host.to_ascii_lowercase());
                }
            }
        }
    }
    hosts.sort_unstable();
    hosts.dedup();
    Ok(hosts)
}

fn short_name(name: &str) -> &str {
    name.trim().trim_end_matches('.').split('.').next().unwrap_or("")
}

#[derive(Default)]
struct LocalNames {
    full: HashSet<String>,
    short: HashSet<String>,
}

impl LocalNames {
    fn insert(&mut self, name: &str) {
        let name = name.trim().trim_end_matches('.').to_ascii_lowercase();
        if !name.is_empty() {
            self.short.insert(short_name(&name).to_owned());
            self.full.insert(name);
        }
    }

    fn matches(&self, name: &str) -> bool {
        let name = name.rsplit('@').next().unwrap_or(name).trim_end_matches('.').to_ascii_lowercase();
        matches!(name.as_str(), "localhost" | "127.0.0.1" | "::1")
            || self.full.contains(&name)
            || (!name.contains('.') && self.short.contains(&name))
    }
}

pub(super) struct FleetTarget {
    pub host: String,
    pub is_local: bool,
}

fn selected(names: &[&str], only: &[String], exclude: &[String]) -> bool {
    let normalize = |patterns: &[String]| -> Vec<String> {
        patterns.iter()
            .map(|pattern| pattern.trim().to_ascii_lowercase())
            .filter(|pattern| !pattern.is_empty())
            .collect()
    };
    let only = normalize(only);
    let exclude = normalize(exclude);
    let any = |patterns: &[String]| patterns.iter().any(|pattern| {
        names.iter().any(|name| name.to_ascii_lowercase().contains(pattern))
    });
    (only.is_empty() || any(&only)) && !any(&exclude)
}

async fn local_hostname() -> String {
    #[cfg(unix)]
    {
        let mut buf = [0u8; 256];
        // SAFETY: `buf` is valid writable memory of length `buf.len()`.
        if unsafe { libc::gethostname(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len()) } == 0 {
            let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            let name = String::from_utf8_lossy(&buf[..end]).trim().to_owned();
            if !name.is_empty() {
                return name;
            }
        }
        std::env::var("HOSTNAME")
            .ok()
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_default()
    }
    #[cfg(not(unix))]
    {
        if let Some(name) = std::env::var("COMPUTERNAME")
            .ok()
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty())
        {
            return name;
        }
        run_read("hostname", &[], 5, 1024)
            .await
            .ok()
            .filter(|value| value.exit_code == 0)
            .map(|value| value.stdout.trim().to_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_default()
    }
}

fn build_local_names(hostname: &str, tailnet: Option<&Value>) -> LocalNames {
    let mut local = LocalNames::default();
    local.insert(hostname);
    if let Some(status) = tailnet {
        for name in node_names(&status["Self"]) {
            local.insert(name);
        }
        if let Some(ips) = status["Self"]["TailscaleIPs"].as_array() {
            local.full.extend(ips.iter().filter_map(Value::as_str).map(str::to_ascii_lowercase));
        }
    }
    local
}

async fn ssh_hostname(host: &str) -> Option<String> {
    let output = run_read("ssh", &["-G", "--", host], 5, 64 * 1024).await.ok()?;
    if output.exit_code != 0 {
        return None;
    }
    output.stdout.lines().find_map(|line| line.strip_prefix("hostname "))
        .map(str::trim).map(str::to_owned)
}

async fn resolve_ssh_hostnames(
    entries: &[String],
    local: &LocalNames,
    only: &[String],
    exclude: &[String],
) -> Vec<Option<String>> {
    let mut resolved = vec![None; entries.len()];
    let semaphore = Arc::new(Semaphore::new(SSH_RESOLVE_CONCURRENCY));
    let mut jobs = JoinSet::new();
    for (index, host) in entries.iter().enumerate() {
        let destination = host.rsplit('@').next().unwrap_or(host);
        if local.matches(destination) || !selected(&[host.as_str(), destination], only, exclude) {
            continue;
        }
        let host = host.clone();
        let semaphore = Arc::clone(&semaphore);
        jobs.spawn(async move {
            let _permit = semaphore.acquire_owned().await.ok();
            (index, ssh_hostname(&host).await)
        });
    }
    while let Some(joined) = jobs.join_next().await {
        if let Ok((index, name)) = joined {
            resolved[index] = name;
        }
    }
    resolved
}

pub(super) async fn resolve_local_hosts(
    cfg: &Config, paths: &Paths, host: &str,
) -> Result<Vec<String>> {
    let entries = list_hosts(cfg, paths)?;
    let (hostname, tailnet) = tokio::join!(
        local_hostname(),
        async { tailscale_status().await.ok() },
    );
    let local = build_local_names(&hostname, tailnet.as_ref());
    let resolved_entries = resolve_ssh_hostnames(&entries, &local, &[], &[]).await;
    let mut local_labels = Vec::new();
    for (entry_host, resolved) in entries.into_iter().zip(resolved_entries) {
        let destination = entry_host.rsplit('@').next().unwrap_or(&entry_host);
        if local.matches(destination) || resolved.as_deref().is_some_and(|name| local.matches(name)) {
            local_labels.push(entry_host);
        }
    }
    let default_label = short_name(&hostname).to_ascii_lowercase();
    let default_label = if valid_host(&default_label) { default_label.as_str() } else { "localhost" };

    let destination = host.rsplit('@').next().unwrap_or(host);
    let exact_match = local.matches(destination)
        || default_label.eq_ignore_ascii_case(host)
        || local_labels.iter().any(|label| {
            label.eq_ignore_ascii_case(host)
                || label.rsplit('@').next().is_some_and(|dest| dest.eq_ignore_ascii_case(destination))
        })
        || ssh_hostname(host).await.as_deref().is_some_and(|name| local.matches(name));

    if !exact_match {
        return Ok(Vec::new());
    }
    let mut candidates = local_labels;
    if !candidates.iter().any(|label| label.eq_ignore_ascii_case(default_label)) {
        candidates.push(default_label.to_owned());
    }
    Ok(candidates)
}

pub(super) async fn targets(
    cfg: &Config, paths: &Paths, only: &[String], exclude: &[String],
) -> Result<Vec<FleetTarget>> {
    let entries = list_hosts(cfg, paths)?;
    let (hostname, tailnet) = tokio::join!(
        local_hostname(),
        async { if entries.is_empty() { None } else { tailscale_status().await.ok() } },
    );
    let local = build_local_names(&hostname, tailnet.as_ref());
    let resolved_entries = resolve_ssh_hostnames(&entries, &local, only, exclude).await;

    let mut local_labels = Vec::new();
    let mut remote = Vec::new();
    for (host, resolved) in entries.into_iter().zip(resolved_entries) {
        let destination = host.rsplit('@').next().unwrap_or(&host);
        if local.matches(destination) || resolved.as_deref().is_some_and(|name| local.matches(name)) {
            local_labels.push(host);
        } else if selected(&[&host, destination], only, exclude) {
            remote.push(FleetTarget { host, is_local: false });
        }
    }

    let default_label = short_name(&hostname).to_ascii_lowercase();
    let default_label = if valid_host(&default_label) { default_label.as_str() } else { "localhost" };
    let mut names: Vec<&str> = local_labels.iter().map(String::as_str).collect();
    names.extend([default_label, "localhost"]);
    names.extend(local.full.iter().map(String::as_str));
    if selected(&names, only, exclude) {
        let label = local_labels.iter()
            .find(|host| selected(&[host.as_str()], only, exclude))
            .or_else(|| local_labels.first()).map(String::as_str).unwrap_or(default_label);
        remote.insert(0, FleetTarget { host: label.to_owned(), is_local: true });
    }
    Ok(remote)
}
