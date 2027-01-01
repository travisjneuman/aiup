//! Shared serializable data structures used across catalog, providers, engine, and TUI.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlatformKind {
    #[serde(rename = "macos")]
    MacOs,
    Linux,
    Windows,
}

impl PlatformKind {
    pub fn current() -> Self {
        #[cfg(target_os = "macos")]
        {
            Self::MacOs
        }
        #[cfg(target_os = "windows")]
        {
            Self::Windows
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            Self::Linux
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::MacOs => "macos",
            Self::Linux => "linux",
            Self::Windows => "windows",
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "macos" | "darwin" | "osx" => Some(Self::MacOs),
            "linux" => Some(Self::Linux),
            "windows" | "win" | "win32" => Some(Self::Windows),
            _ => None,
        }
    }
}

impl fmt::Display for PlatformKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryDef {
    pub id: String,
    pub order: u32,
    pub name: String,
    pub emoji: String,
    #[serde(default)]
    pub blurb: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformTarget {
    pub channel: String,
    pub spec: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogEntry {
    pub id: String,
    pub category: String,
    pub kind: String,
    pub lifecycle: String,
    pub label: String,
    pub docs: String,
    #[serde(default)]
    pub macos_package: String,
    #[serde(default)]
    pub update_endpoint: String,
    #[serde(default)]
    pub linux_targets: Vec<PlatformTarget>,
    #[serde(default)]
    pub windows_targets: Vec<PlatformTarget>,
    #[serde(default)]
    pub linux_default: String,
    #[serde(default)]
    pub windows_default: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub commands: Vec<String>,
    #[serde(default)]
    pub processes: Vec<String>,
    #[serde(default)]
    pub linux_data: Vec<String>,
    #[serde(default)]
    pub windows_data: Vec<String>,
}

impl CatalogEntry {
    pub fn targets_for(&self, platform: PlatformKind) -> &[PlatformTarget] {
        match platform {
            PlatformKind::Linux => &self.linux_targets,
            PlatformKind::Windows => &self.windows_targets,
            PlatformKind::MacOs => &[],
        }
    }

    pub fn default_channel(&self, platform: PlatformKind) -> &str {
        let configured = match platform {
            PlatformKind::Linux => self.linux_default.as_str(),
            PlatformKind::Windows => self.windows_default.as_str(),
            PlatformKind::MacOs => return self.kind.as_str(),
        };
        if !configured.is_empty() {
            return configured;
        }
        self.targets_for(platform)
            .first()
            .map(|target| target.channel.as_str())
            .unwrap_or("")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Target {
    pub id: String,
    pub channel: String,
    pub spec: String,
    pub label: String,
    #[serde(default)]
    pub commands: Vec<String>,
    #[serde(default)]
    pub processes: Vec<String>,
    #[serde(default)]
    pub is_system: bool,
    #[serde(default)]
    pub is_bulk: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Installed {
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    pub channel: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bulk_count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bulk_unit_singular: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bulk_unit_plural: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Latest {
    pub version: String,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_notes: Option<String>,
    #[serde(default)]
    pub checked: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Privilege {
    #[default]
    None,
    Sudo,
    HelperSudo,
    Elevated,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExecutionLane {
    System,
    Infra,
    User(String),
    TransportLast,
}

impl Default for ExecutionLane {
    fn default() -> Self {
        Self::User(String::new())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Step {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    #[serde(default)]
    pub privilege: Privilege,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_timeout_secs: Option<u64>,
    #[serde(default)]
    pub needs_tty: bool,
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installer_url: Option<String>,
    /// The program may end its output with one JSON line that names the outcome.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reports_state: bool,
    /// Continue executing remaining steps in this action even if this step fails or times out.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub continue_on_error: bool,
    /// Non-zero exit codes treated as non-fatal success for this step (e.g. winget unchanged/no-applicable).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow_exit_codes: Vec<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Action {
    pub target: Target,
    pub kind: String,
    #[serde(default)]
    pub steps: Vec<Step>,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub result: String,
    #[serde(default)]
    pub system_covered: bool,
    pub lane: ExecutionLane,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BulkSummary {
    pub updated: u32,
    pub unchanged: u32,
    pub failed: u32,
    pub unit_singular: String,
    pub unit_plural: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ToolResult {
    pub tool: String,
    #[serde(default)]
    pub channel: String,
    pub result: String,
    #[serde(default)]
    pub before: String,
    #[serde(default)]
    pub after: String,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub warning: bool,
    #[serde(default)]
    pub duration: u64,
    #[serde(default)]
    pub system_covered: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bulk: Option<BulkSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PackageRecord {
    pub manager: String,
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub explicit: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    #[serde(default)]
    pub commands: Vec<String>,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RebootStatus {
    pub needed: bool,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub services: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SystemUpdateSummary {
    pub manager: String,
    #[serde(default)]
    pub count: u32,
    #[serde(default)]
    pub items: Vec<String>,
    #[serde(default)]
    pub note: String,
}
