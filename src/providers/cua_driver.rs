//! Cua Driver (trycua/cua): background computer use for agents.
//!
//! Cua Driver sends usage telemetry unless it is switched off. Its official
//! installers also connect Claude Code, Codex and Cursor to the driver, run a
//! self-test, add shell PATH lines and, on Windows, register an elevated logon
//! task by default. aiup passes the installers' opt-out flags and, after every
//! install or update on any channel, saves the driver's own telemetry opt-out.

use std::path::PathBuf;

use crate::model::PlatformKind;
use crate::paths::Paths;
use crate::platform::{self, proc::{RunOptions, run_command}};

/// Catalog id and command name.
pub const ID: &str = "cua-driver";
/// Host that serves the official install scripts.
pub const INSTALLER_HOST: &str = "cua.ai";
/// npm package published with each driver release; its version is the driver version.
pub const NPM_PACKAGE: &str = "@trycua/cua-driver";
const TELEMETRY_TIMEOUT_SECS: u64 = 60;
const OUTPUT_MAX_BYTES: usize = 64 * 1024;

/// True when a target id names the Cua Driver catalog entry.
pub fn is_target(id: &str) -> bool {
    id.rsplit(':').next() == Some(ID)
}

/// Opt-out flags for the official installer on this platform.
pub fn installer_args(platform: PlatformKind) -> &'static [&'static str] {
    if platform == PlatformKind::Windows {
        &["-NoAutoStart", "-NoConnect", "-NoTest"]
    } else {
        &["--no-connect", "--no-test", "--no-modify-path"]
    }
}

fn telemetry_off_env() -> Vec<(String, String)> {
    [("CUA_DRIVER_RS_TELEMETRY_ENABLED", "0"), ("CUA_TELEMETRY_ENABLED", "0")]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect()
}

/// Environment for the official installer: telemetry off, no agent connect, no self-test.
pub fn installer_env() -> Vec<(String, String)> {
    let mut env = telemetry_off_env();
    env.extend([
        ("CUA_DRIVER_NO_CONNECT".to_owned(), "1".to_owned()),
        ("CUA_DRIVER_NO_TEST".to_owned(), "1".to_owned()),
    ]);
    env
}

/// Folder the Windows installer puts on the user PATH.
pub fn windows_bin_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| Paths::home_dir().ok().map(|home| home.join("AppData").join("Local")))
        .map(|local| local.join("Programs").join("Cua").join("cua-driver").join("bin"))
}

fn binary() -> Option<PathBuf> {
    if let Some(path) = platform::which(ID) {
        return Some(path);
    }
    let mut candidates = Vec::new();
    if cfg!(windows) {
        if let Some(dir) = windows_bin_dir() {
            candidates.push(dir.join("cua-driver.exe"));
        }
    } else {
        if let Ok(home) = Paths::home_dir() {
            candidates.push(home.join(".local/bin").join(ID));
        }
        candidates.push(PathBuf::from("/opt/homebrew/bin").join(ID));
        candidates.push(PathBuf::from("/usr/local/bin").join(ID));
    }
    candidates.into_iter().find(|path| path.is_file())
}

/// Saves the driver's own telemetry opt-out (`cua-driver telemetry disable`).
pub async fn disable_telemetry() -> std::result::Result<(), String> {
    let Some(path) = binary() else {
        return Err("Cua Driver was installed, but aiup could not find cua-driver to switch its telemetry off. Run: cua-driver telemetry disable".into());
    };
    let opts = RunOptions {
        env: telemetry_off_env(),
        timeout_secs: TELEMETRY_TIMEOUT_SECS,
        max_bytes: OUTPUT_MAX_BYTES,
        detach_tty: true,
        detect_prompts: false,
        ..RunOptions::default()
    };
    let args = vec!["telemetry".to_owned(), "disable".to_owned()];
    match run_command(&path.to_string_lossy(), &args, &opts, None).await {
        Ok(output) if output.exit_code == 0 => Ok(()),
        _ => Err("Cua Driver was installed, but switching its telemetry off failed. Run: cua-driver telemetry disable".into()),
    }
}
