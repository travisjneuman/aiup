//! Chrome for Testing that agent-browser keeps in `~/.agent-browser/browsers`.
//!
//! `agent-browser install` adds each Chrome build next to the older ones, and
//! agent-browser picks a cached build by folder name. Name order puts
//! `chrome-159.0.8154.59` above `chrome-159.0.8154.112`, so after an update aiup
//! points agent-browser config files at the newest build. Older builds stay on
//! disk for rollback.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;

use super::{BoxFuture, Provider, ProviderContext, make_step, single_step_action};
use crate::error::{AiupError, Result};
use crate::model::{Action, ExecutionLane, Installed, Latest, Privilege, Target};
use crate::paths::{self, write_private_atomic};
use crate::platform;
use crate::versions::version_cmp;

/// Channel and catalog id for the Chrome build agent-browser drives.
pub const CHANNEL: &str = "agent-browser-chrome";
const CFT_URL: &str = "https://googlechromelabs.github.io/chrome-for-testing/last-known-good-versions.json";
const CFT_MAX_BYTES: usize = 64 * 1024;
const CONFIG_MAX_BYTES: usize = 256 * 1024;
const INSTALL_TIMEOUT_SECS: u64 = 1800;
const KEY: &str = "executablePath";

struct AgentBrowserChromeProvider;

pub fn providers() -> Vec<Arc<dyn Provider>> {
    vec![Arc::new(AgentBrowserChromeProvider)]
}

#[derive(Deserialize)]
struct KnownGood {
    channels: KnownGoodChannels,
}

#[derive(Deserialize)]
struct KnownGoodChannels {
    #[serde(rename = "Stable")]
    stable: KnownGoodChannel,
}

#[derive(Deserialize)]
struct KnownGoodChannel {
    version: String,
}

struct Build {
    name: String,
    version: String,
    binary: PathBuf,
}

/// Chrome for Testing publishes builds for these targets only (agent-browser's own list).
fn supported() -> bool {
    cfg!(any(
        target_os = "macos",
        all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")),
        all(target_os = "windows", target_arch = "x86_64"),
    ))
}

fn agent_browser_home() -> Option<PathBuf> {
    paths::home_dir().ok().map(|home| home.join(".agent-browser"))
}

fn valid_version(version: &str) -> bool {
    version.len() <= 32
        && version.split('.').count() >= 2
        && version.split('.').all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

fn binary_in(dir: &Path) -> Option<PathBuf> {
    let candidates: &[&str] = if cfg!(target_os = "macos") {
        &[
            "Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
            "chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
            "chrome-mac-x64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
        ]
    } else if cfg!(windows) {
        &["chrome.exe", "chrome-win64/chrome.exe"]
    } else {
        &["chrome", "chrome-linux64/chrome", "chrome-linux-arm64/chrome"]
    };
    candidates.iter().map(|rel| dir.join(rel)).find(|path| path.is_file())
}

fn builds(root: &Path) -> Vec<Build> {
    let Ok(entries) = fs::read_dir(root.join("browsers")) else { return Vec::new() };
    entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name().into_string().ok()?;
            let version = name.strip_prefix("chrome-")?.to_owned();
            if !valid_version(&version) || !entry.file_type().ok()?.is_dir() {
                return None;
            }
            let binary = binary_in(&entry.path())?;
            Some(Build { name, version, binary })
        })
        .collect()
}

fn newest(builds: &[Build]) -> Option<&Build> {
    builds.iter().max_by(|a, b| version_cmp(&a.version, &b.version))
}

/// The build agent-browser launches when no config names one: the last folder name.
fn by_name(builds: &[Build]) -> Option<&Build> {
    builds.iter().max_by(|a, b| a.name.cmp(&b.name))
}

fn normalized(path: &str) -> String {
    let path = path.replace('\\', "/");
    if cfg!(windows) { path.to_ascii_lowercase() } else { path }
}

/// Returns the managed build a configured path points into, if any.
fn build_for<'a>(builds: &'a [Build], root: &Path, configured: &str) -> Option<&'a Build> {
    let configured = normalized(configured);
    builds.iter().find(|build| {
        let dir = normalized(&root.join("browsers").join(&build.name).to_string_lossy());
        configured.strip_prefix(&dir).is_some_and(|rest| rest.starts_with('/'))
    })
}

fn read_config(path: &Path) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > CONFIG_MAX_BYTES as u64 {
        return None;
    }
    fs::read_to_string(path).ok()
}

fn configured_path(text: &str) -> Option<String> {
    let value: Value = serde_json::from_str(text).ok()?;
    value.get(KEY)?.as_str().map(str::to_owned)
}

/// Folders where agent-browser profiles keep their own `config.json` next to a profile.
fn data_roots() -> Vec<PathBuf> {
    let home = paths::home_dir().ok();
    if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from).into_iter().collect()
    } else if cfg!(target_os = "macos") {
        home.map(|home| home.join("Library").join("Application Support")).into_iter().collect()
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| home.map(|home| home.join(".local").join("share")))
            .into_iter()
            .collect()
    }
}

fn profile_configs() -> Vec<PathBuf> {
    let mut configs = Vec::new();
    for root in data_roots() {
        let Ok(entries) = fs::read_dir(&root) else { continue };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if name.starts_with("agent-browser") && entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                let config = entry.path().join("config.json");
                if config.is_file() {
                    configs.push(config);
                }
            }
        }
    }
    configs.sort();
    configs
}

/// Version agent-browser launches today: the one its user config names, or the folder-name pick.
fn effective(root: &Path, builds: &[Build]) -> Option<(String, PathBuf)> {
    let configured = read_config(&root.join("config.json")).and_then(|text| configured_path(&text));
    let build = configured
        .as_deref()
        .and_then(|path| build_for(builds, root, path))
        .or_else(|| if configured.is_some() { newest(builds) } else { by_name(builds) })?;
    Some((build.version.clone(), build.binary.clone()))
}

fn replace_path(text: &str, old: &str, new: &str) -> Result<String> {
    let old_json = serde_json::to_string(old)?;
    let new_json = serde_json::to_string(new)?;
    if text.matches(&old_json).count() != 1 {
        return Err(AiupError::Other("the Chrome path is not written exactly once".into()));
    }
    Ok(text.replacen(&old_json, &new_json, 1))
}

fn insert_path(text: &str, new: &str) -> Result<String> {
    let new_json = serde_json::to_string(new)?;
    let open = text.find('{').ok_or_else(|| AiupError::Other("the config is not a JSON object".into()))?;
    let (head, tail) = text.split_at(open + 1);
    let separator = if tail.trim_start().starts_with('}') { "" } else { "," };
    Ok(format!("{head}\n  \"{KEY}\": {new_json}{separator}{tail}"))
}

fn write_checked(path: &Path, text: &str, expected: &str) -> Result<()> {
    if configured_path(text).as_deref() != Some(expected) {
        return Err(AiupError::Other("the edited config did not parse back to the new Chrome path".into()));
    }
    write_private_atomic(path, text.as_bytes())
}

/// Outcome of pointing agent-browser configs at the newest Chrome build.
#[derive(Debug, Default)]
pub struct Repoint {
    pub changed: Vec<String>,
    pub skipped: Vec<String>,
}

/// Points every agent-browser config that names an older managed Chrome build at the
/// newest one. The user config also gets an explicit path when folder-name order would
/// pick an older build. Paths outside the managed folder are left alone.
pub fn repoint_configs() -> Repoint {
    let mut outcome = Repoint::default();
    let Some(root) = agent_browser_home() else { return outcome };
    let all = builds(&root);
    let Some(target) = newest(&all) else { return outcome };
    let new_path = target.binary.to_string_lossy().into_owned();
    let user_config = root.join("config.json");

    let mut configs = vec![user_config.clone()];
    configs.extend(profile_configs());
    for config in configs {
        let shown = config.display().to_string();
        let is_user = config == user_config;
        let text = match read_config(&config) {
            Some(text) => text,
            None if is_user && !config.exists() => {
                if by_name(&all).is_some_and(|build| build.version != target.version) {
                    let created = format!("{{\n  \"{KEY}\": {}\n}}\n", serde_json::to_string(&new_path).unwrap_or_default());
                    match write_checked(&config, &created, &new_path) {
                        Ok(()) => outcome.changed.push(format!("{shown}: created, Chrome {}", target.version)),
                        Err(err) => outcome.skipped.push(format!("{shown}: {err}")),
                    }
                }
                continue;
            }
            None => {
                outcome.skipped.push(format!("{shown}: not a readable regular file"));
                continue;
            }
        };
        let parsed = match serde_json::from_str::<Value>(&text) {
            Ok(value) if value.is_object() => value,
            _ => {
                outcome.skipped.push(format!("{shown}: not a JSON object"));
                continue;
            }
        };
        let edited = match parsed.get(KEY) {
            Some(Value::String(current)) => {
                let Some(build) = build_for(&all, &root, current.as_str()) else { continue };
                if !version_cmp(&build.version, &target.version).is_lt() {
                    continue;
                }
                replace_path(&text, current.as_str(), &new_path)
            }
            Some(_) => {
                outcome.skipped.push(format!("{shown}: {KEY} is not a string"));
                continue;
            }
            None if is_user && by_name(&all).is_some_and(|build| build.version != target.version) => {
                insert_path(&text, &new_path)
            }
            None => continue,
        };
        match edited.and_then(|text| write_checked(&config, &text, &new_path)) {
            Ok(()) => outcome.changed.push(format!("{shown}: Chrome {}", target.version)),
            Err(err) => outcome.skipped.push(format!("{shown}: {err}")),
        }
    }
    outcome
}

impl AgentBrowserChromeProvider {
    fn action(&self, target: &Target, kind: &str) -> Result<Action> {
        if !supported() {
            return Err(AiupError::PlatformUnsupported("Chrome for Testing has no build for this platform.".into()));
        }
        let program = platform::which("agent-browser").ok_or_else(|| {
            AiupError::Other("Install agent-browser first; it downloads its own Chrome.".into())
        })?;
        let step = make_step(
            program.to_string_lossy().into_owned(),
            vec!["install".into()],
            Privilege::None,
            INSTALL_TIMEOUT_SECS,
            "Download the current Chrome for Testing build for agent-browser",
        );
        Ok(single_step_action(target, kind, step, ExecutionLane::User(CHANNEL.into())))
    }
}

impl Provider for AgentBrowserChromeProvider {
    fn name(&self) -> &'static str {
        CHANNEL
    }

    fn is_available<'a>(&'a self, _ctx: &'a ProviderContext) -> BoxFuture<'a, bool> {
        Box::pin(async move { supported() && platform::which("agent-browser").is_some() })
    }

    fn installed<'a>(&'a self, _ctx: &'a ProviderContext, _target: &'a Target) -> BoxFuture<'a, Result<Option<Installed>>> {
        Box::pin(async move {
            let Some(root) = agent_browser_home() else { return Ok(None) };
            let all = builds(&root);
            Ok(effective(&root, &all).map(|(version, path)| Installed {
                version,
                path: Some(path),
                channel: CHANNEL.into(),
                ..Installed::default()
            }))
        })
    }

    fn latest<'a>(&'a self, ctx: &'a ProviderContext, _target: &'a Target) -> BoxFuture<'a, Result<Option<Latest>>> {
        Box::pin(async move {
            let known: KnownGood = ctx.net.get_json_cached(CFT_URL, ctx.net.default_timeout_secs(), CFT_MAX_BYTES).await?;
            let version = known.channels.stable.version;
            if !valid_version(&version) {
                return Err(AiupError::Other("Chrome for Testing reported an invalid Stable version.".into()));
            }
            Ok(Some(Latest { version, source: "Chrome for Testing Stable".into(), checked: true, ..Latest::default() }))
        })
    }

    fn install<'a>(&'a self, _ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(async move { self.action(target, "install") })
    }

    fn update<'a>(&'a self, _ctx: &'a ProviderContext, target: &'a Target) -> BoxFuture<'a, Result<Action>> {
        Box::pin(async move { self.action(target, "update") })
    }
}
