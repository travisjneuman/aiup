//! Portable preferences and policy gates.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{AiupError, Result};
use crate::paths::Paths;
use crate::timeutil::{parse_ymd, today_local_ymd};

pub(crate) const MAX_STATE_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    pub cleanup: String,
    pub system: String,
    pub mas: String,
    pub aur: String,
    pub recipes: String,
    pub sudo: String,
    pub extras: BTreeMap<String, String>,
    pub excluded: Vec<String>,
    pub holds: BTreeMap<String, String>,
    pub groups: BTreeMap<String, Vec<String>>,
    #[serde(flatten)]
    pub extra_fields: BTreeMap<String, Value>,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            cleanup: "auto".into(),
            system: "auto".into(),
            mas: "auto".into(),
            aur: "trust".into(),
            recipes: "on".into(),
            sudo: "upfront".into(),
            extras: BTreeMap::new(),
            excluded: Vec::new(),
            holds: BTreeMap::new(),
            groups: BTreeMap::new(),
            extra_fields: BTreeMap::new(),
        }
    }
}

impl Preferences {
    pub fn extras_mode(&self, manager: &str) -> &str {
        match self.extras.get(manager).map(String::as_str) {
            Some(value @ ("auto" | "report" | "off")) => value,
            _ => "auto",
        }
    }

    pub fn policy_reason(&self, tool: &str) -> Option<String> {
        if self.excluded.iter().any(|id| id == tool) {
            return Some(format!("Excluded by preference. Run aiup include {tool} to restore."));
        }
        self.holds.get(tool).and_then(|until| {
            (parse_ymd(until).is_some() && until >= &today_local_ymd()).then(|| {
                format!("Held through {until}. Run aiup unhold {tool} to restore.")
            })
        })
    }

    pub(crate) fn from_value(value: Value) -> Self {
        let mut prefs = Self::default();
        let Value::Object(fields) = value else {
            return prefs;
        };
        for (key, value) in fields {
            match key.as_str() {
                "excluded" => {
                    prefs.excluded = strings(&value).filter(|id| valid_id(id)).map(str::to_owned).collect();
                    prefs.excluded.sort();
                    prefs.excluded.dedup();
                }
                "holds" => {
                    if let Value::Object(entries) = value {
                        for (id, date) in entries {
                            if let Some(date) = date.as_str() {
                                let _ = hold_tool(&mut prefs, &id, date);
                            }
                        }
                    }
                }
                "groups" => {
                    if let Value::Object(entries) = value {
                        for (name, members) in entries {
                            let members: Vec<_> = strings(&members)
                                .filter(|member| valid_id(member))
                                .map(str::to_owned)
                                .collect();
                            if !members.is_empty() {
                                let _ = set_group(&mut prefs, &name, &members);
                            }
                        }
                    }
                }
                "extras" => {
                    if let Value::Object(entries) = value {
                        for (manager, mode) in entries {
                            if let Some(mode) = mode.as_str() {
                                prefs.extras.insert(manager, mode.to_owned());
                            }
                        }
                    }
                }
                "cleanup" | "system" | "mas" | "aur" | "recipes" | "sudo" => {
                    if let Some(setting) = value.as_str() {
                        let _ = set_setting(&mut prefs, &key, setting);
                    }
                }
                _ => {
                    prefs.extra_fields.insert(key, value);
                }
            }
        }
        prefs
    }
}

pub(crate) fn strings(value: &Value) -> impl Iterator<Item = &str> {
    value.as_array().into_iter().flatten().filter_map(Value::as_str)
}

pub(crate) fn read_bounded(path: &Path) -> Result<Option<Vec<u8>>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if !meta.is_file() => {
            return Err(AiupError::Config(format!("Expected a regular file at {}.", path.display())));
        }
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    }
    let mut bytes = Vec::new();
    File::open(path)?.take((MAX_STATE_BYTES + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_STATE_BYTES {
        return Err(AiupError::Config(format!("{} exceeds 1 MiB.", path.display())));
    }
    Ok(Some(bytes))
}

pub fn load_preferences(paths: &Paths) -> Result<Preferences> {
    let Some(data) = read_bounded(&paths.preferences_file())? else {
        return Ok(Preferences::default());
    };
    Ok(Preferences::from_value(serde_json::from_slice(&data)?))
}

pub fn save_preferences(paths: &Paths, prefs: &Preferences) -> Result<()> {
    let mut data = serde_json::to_vec_pretty(prefs)?;
    data.push(b'\n');
    if data.len() > MAX_STATE_BYTES {
        return Err(AiupError::Config("Preferences exceed 1 MiB.".into()));
    }
    Paths::write_private_atomic(&paths.preferences_file(), &data)
}

pub fn set_setting(prefs: &mut Preferences, key: &str, value: &str) -> Result<()> {
    if let Some(manager) = key.strip_prefix("extras ").or_else(|| key.strip_prefix("extras:")) {
        return set_extras(prefs, manager, value);
    }
    let (setting, allowed): (&mut String, &[&str]) = match key {
        "cleanup" => (&mut prefs.cleanup, &["auto", "review"]),
        "system" => (&mut prefs.system, &["auto", "ask", "report"]),
        "mas" => (&mut prefs.mas, &["auto", "report", "off"]),
        "aur" => (&mut prefs.aur, &["trust", "auto", "review"]),
        "recipes" => (&mut prefs.recipes, &["on", "off"]),
        "sudo" => (&mut prefs.sudo, &["upfront", "prompt", "never"]),
        _ => return Err(AiupError::Usage(format!("Unknown setting {key}"))),
    };
    if !allowed.contains(&value) {
        return Err(AiupError::Usage(format!("{key} accepts {}", allowed.join(", "))));
    }
    *setting = if key == "aur" && value == "auto" { "trust" } else { value }.to_owned();
    Ok(())
}

pub fn set_extras(prefs: &mut Preferences, manager: &str, value: &str) -> Result<()> {
    if !valid_name(manager) || !matches!(value, "auto" | "report" | "off") {
        return Err(AiupError::Usage("Use aiup settings extras <manager> auto|report|off".into()));
    }
    prefs.extras.insert(manager.to_owned(), value.to_owned());
    Ok(())
}

pub(crate) fn valid_name(name: &str) -> bool {
    name.as_bytes().first().is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

pub(crate) fn valid_package(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('-') && !name.starts_with('/')
        && !name.split('/').any(|part| part.is_empty() || part == "." || part == "..")
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || b"@+._/:-".contains(&c))
}

pub(crate) fn valid_id(id: &str) -> bool {
    if let Some((manager, package)) = id.strip_prefix("pkg:").and_then(|v| v.split_once(':')) {
        return valid_name(manager) && valid_package(package);
    }
    id.strip_prefix("usr:").is_some_and(crate::catalog::valid_recipe_id)
        || ["mas:", "bc:", "bf:", "di:app:", "system:"].iter().any(|prefix| {
            id.strip_prefix(*prefix).is_some_and(valid_package)
        })
        || valid_name(id)
}

fn require_id(id: &str) -> Result<()> {
    if let Some((manager, "*")) = id.strip_prefix("pkg:").and_then(|v| v.split_once(':')) {
        return Err(AiupError::Usage(format!(
            "Use aiup settings extras {manager} off to disable the whole lane"
        )));
    }
    if !valid_id(id) {
        return Err(AiupError::Usage(format!("Invalid tool ID {id}")));
    }
    Ok(())
}

pub fn exclude_tool(prefs: &mut Preferences, tool: &str) -> Result<()> {
    require_id(tool)?;
    if !prefs.excluded.iter().any(|id| id == tool) {
        prefs.excluded.push(tool.to_owned());
        prefs.excluded.sort();
    }
    Ok(())
}

pub fn include_tool(prefs: &mut Preferences, tool: &str) -> Result<()> {
    require_id(tool)?;
    prefs.excluded.retain(|id| id != tool);
    Ok(())
}

pub fn hold_tool(prefs: &mut Preferences, tool: &str, until: &str) -> Result<()> {
    require_id(tool)?;
    if parse_ymd(until).is_none() {
        return Err(AiupError::Usage("Use a valid hold date in YYYY-MM-DD format".into()));
    }
    prefs.holds.insert(tool.to_owned(), until.to_owned());
    Ok(())
}

pub fn unhold_tool(prefs: &mut Preferences, tool: &str) -> Result<()> {
    require_id(tool)?;
    prefs.holds.remove(tool);
    Ok(())
}

pub fn set_group(prefs: &mut Preferences, name: &str, tools: &[String]) -> Result<()> {
    if !valid_name(name) || name.len() > 40 || tools.is_empty() {
        return Err(AiupError::Usage("A group needs a valid name and at least one tool".into()));
    }
    for tool in tools {
        require_id(tool)?;
    }
    let mut members = Vec::new();
    for tool in tools {
        if !members.contains(tool) {
            members.push(tool.clone());
        }
    }
    prefs.groups.insert(name.to_owned(), members);
    Ok(())
}

pub fn remove_group(prefs: &mut Preferences, name: &str) -> Result<()> {
    if !valid_name(name) || name.len() > 40 {
        return Err(AiupError::Usage("Invalid group name".into()));
    }
    prefs.groups.remove(name);
    Ok(())
}

pub fn format_preferences(prefs: &Preferences) -> String {
    let mut lines = vec![
        format!("cleanup  {}", prefs.cleanup),
        format!("system   {}", prefs.system),
        format!("mas      {}", prefs.mas),
        format!("aur      {}", prefs.aur),
        format!("recipes  {}", prefs.recipes),
        format!("sudo     {}", prefs.sudo),
    ];
    lines.extend(prefs.extras.iter().map(|(manager, mode)| format!("extras   {manager} {mode}")));
    lines.extend(prefs.excluded.iter().map(|tool| format!("exclude  {tool}")));
    lines.extend(prefs.holds.iter().map(|(tool, until)| format!("hold     {tool} {until}")));
    lines.extend(prefs.groups.iter().map(|(name, tools)| format!("group    {name} {}", tools.join(" "))));
    lines.join("\n") + "\n"
}
