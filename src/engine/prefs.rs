//! Portable preferences and policy gates.

use std::collections::BTreeMap;
use std::fs::OpenOptions;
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
    /// Tool ID to the program that updates it on this computer. Never exported or imported.
    pub updaters: BTreeMap<String, String>,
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
            updaters: BTreeMap::new(),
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

    /// The program set with `aiup settings updater` for `tool`.
    pub fn updater(&self, tool: &str) -> Option<&str> {
        self.updaters.iter().find(|(id, _)| policy_ids_match(id, tool)).map(|(_, path)| path.as_str())
    }

    pub fn policy_reason(&self, tool: &str) -> Option<String> {
        if let Some(matched) = self.excluded.iter().find(|id| policy_ids_match(id, tool)) {
            return Some(format!("Excluded by preference. Run aiup include {matched} to restore."));
        }
        let mut today: Option<(i32, u8, u8)> = None;
        let mut active: Option<(&str, &str, (i32, u8, u8))> = None;
        for (id, until) in &self.holds {
            if !policy_ids_match(id, tool) {
                continue;
            }
            let Some(date) = parse_ymd(until) else {
                continue;
            };
            let current = *today.get_or_insert_with(|| {
                parse_ymd(&today_local_ymd()).unwrap_or((0, 0, 0))
            });
            if date >= current && active.is_none_or(|(_, _, best)| date > best) {
                active = Some((id.as_str(), until.as_str(), date));
            }
        }
        active.map(|(matched, until, _)| {
            format!("Held through {until}. Run aiup unhold {matched} to restore.")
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
                    for id in strings(&value) {
                        let _ = exclude_tool(&mut prefs, id);
                    }
                }
                "holds" => {
                    if let Value::Object(entries) = value {
                        for (id, date) in entries {
                            if let Some(date) = date.as_str() {
                                let _ = merge_hold(&mut prefs, &id, date);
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
                "updaters" => {
                    if let Value::Object(entries) = value {
                        // Keep unusable paths so the tool is deferred, not updated without its updater.
                        prefs.updaters.extend(entries.into_iter().map(|(id, path)| {
                            (id, path.as_str().unwrap_or_default().to_owned())
                        }));
                    }
                }
                "extras" => {
                    if let Value::Object(entries) = value {
                        for (manager, mode) in entries {
                            if let Some(mode) = mode.as_str() {
                                let _ = set_extras(&mut prefs, &manager, mode);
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
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = match opts.open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        #[cfg(unix)]
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
            return Err(AiupError::Config(format!("Expected a regular file at {}.", path.display())));
        }
        Err(err) => return Err(err.into()),
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(AiupError::Config(format!("Expected a regular file at {}.", path.display())));
    }
    let initial_cap = usize::try_from(meta.len().min(MAX_STATE_BYTES as u64)).unwrap_or(0);
    let mut bytes = Vec::with_capacity(initial_cap);
    file.take((MAX_STATE_BYTES + 1) as u64).read_to_end(&mut bytes)?;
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

/// Sets or clears (`off`) the program that updates `tool` on this computer.
pub fn set_updater(prefs: &mut Preferences, tool: &str, value: &str) -> Result<()> {
    require_id(tool)?;
    if value != "off" {
        let path = Path::new(value);
        if !path.is_absolute() || !path.is_file() {
            return Err(AiupError::Usage(format!("updater needs the full path to an existing file, or off. Got {value}")));
        }
    }
    prefs.updaters.retain(|id, _| !policy_ids_match(id, tool));
    if value != "off" {
        prefs.updaters.insert(tool.to_owned(), value.to_owned());
    }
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

pub(crate) fn valid_package_spec(manager: &str, package: &str) -> bool {
    if manager == "nix" {
        if let Some((flake, attr)) = package.split_once('#') {
            return valid_package(flake.strip_prefix("flake:").unwrap_or(flake))
                && valid_package(attr);
        }
    }
    valid_package(package)
}

pub(crate) fn valid_id(id: &str) -> bool {
    if let Some((manager, package)) = id.strip_prefix("pkg:").and_then(|v| v.split_once(':')) {
        return valid_name(manager) && valid_package_spec(manager, package);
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PolicyId<'a> {
    Package { manager: &'a str, spec: &'a str },
    Other(&'a str),
}

fn parse_policy_id(id: &str) -> PolicyId<'_> {
    if let Some((manager, spec)) = id.strip_prefix("pkg:").and_then(|v| v.split_once(':')) {
        return PolicyId::Package { manager, spec };
    }
    if let Some(spec) = id.strip_prefix("bc:") {
        return PolicyId::Package { manager: "brew-cask", spec };
    }
    if let Some(spec) = id.strip_prefix("bf:") {
        return PolicyId::Package { manager: "brew", spec };
    }
    if let Some(spec) = id.strip_prefix("mas:") {
        return PolicyId::Package { manager: "mas", spec };
    }
    PolicyId::Other(id)
}

fn split_qualified<'a>(
    spec: &'a str,
    sep: char,
    default_prefix: Option<&str>,
    ignore_case: bool,
) -> Option<(Option<&'a str>, &'a str)> {
    if spec.is_empty() {
        return None;
    }
    let Some((prefix, name)) = spec.rsplit_once(sep) else {
        return Some((None, spec));
    };
    if name.is_empty() || prefix.split(sep).any(str::is_empty) {
        return None;
    }
    let is_default = default_prefix.is_some_and(|def| {
        if ignore_case {
            prefix.eq_ignore_ascii_case(def)
        } else {
            prefix == def
        }
    });
    if is_default {
        Some((None, name))
    } else {
        Some((Some(prefix), name))
    }
}

fn qualified_match(
    a: &str,
    b: &str,
    sep: char,
    default_prefix: Option<&str>,
    ignore_case: bool,
) -> bool {
    let eq = |left: &str, right: &str| {
        if ignore_case {
            left.eq_ignore_ascii_case(right)
        } else {
            left == right
        }
    };
    let (Some((pa, na)), Some((pb, nb))) = (
        split_qualified(a, sep, default_prefix, ignore_case),
        split_qualified(b, sep, default_prefix, ignore_case),
    ) else {
        return false;
    };
    if !eq(na, nb) {
        return false;
    }
    match (pa, pb) {
        (Some(x), Some(y)) => eq(x, y),
        (None, None) => true,
        _ => false,
    }
}

fn normalize_pep503(spec: &str) -> String {
    let base = spec.split('[').next().unwrap_or(spec);
    let base = base.split(['=', '>', '<', '!', '~', '@']).next().unwrap_or(base).trim();
    let mut out = String::with_capacity(base.len());
    let mut prev_sep = false;
    for ch in base.chars() {
        if matches!(ch, '-' | '_' | '.') {
            if !prev_sep && !out.is_empty() {
                out.push('-');
                prev_sep = true;
            }
        } else {
            out.push(ch.to_ascii_lowercase());
            prev_sep = false;
        }
    }
    if out.ends_with('-') {
        out.pop();
    }
    out
}

fn strip_npm_version(spec: &str) -> Option<&str> {
    if let Some(rest) = spec.strip_prefix('@') {
        let (scope, pkg_part) = rest.split_once('/')?;
        let pkg = pkg_part.split_once('@').map_or(pkg_part, |(name, _)| name);
        if scope.is_empty() || pkg.is_empty() {
            return None;
        }
        return Some(&spec[..1 + scope.len() + 1 + pkg.len()]);
    }
    let name = spec.split_once('@').map_or(spec, |(name, _)| name);
    (!name.is_empty()).then_some(name)
}

fn normalize_nix_flake(spec: &str) -> &str {
    if spec.contains('#') {
        spec.strip_prefix("flake:").unwrap_or(spec)
    } else {
        spec
    }
}

fn specs_match(manager: &str, a: &str, b: &str) -> bool {
    let a = a.split_whitespace().next().unwrap_or("");
    let b = b.split_whitespace().next().unwrap_or("");
    if a.is_empty() || b.is_empty() {
        return false;
    }
    match manager {
        "brew" => qualified_match(a, b, '/', Some("homebrew/core"), true),
        "brew-cask" => qualified_match(a, b, '/', Some("homebrew/cask"), true),
        "scoop" => qualified_match(a, b, '/', Some("main"), true),
        "nix" => qualified_match(
            normalize_nix_flake(a),
            normalize_nix_flake(b),
            '#',
            Some("nixpkgs"),
            false,
        ),
        "uv" | "pipx" => {
            let na = normalize_pep503(a);
            let nb = normalize_pep503(b);
            !na.is_empty() && na == nb
        }
        "npm" | "pnpm" | "bun" => strip_npm_version(a)
            .zip(strip_npm_version(b))
            .is_some_and(|(left, right)| left.eq_ignore_ascii_case(right)),
        "go" => {
            let pa = a.split_once('@').map_or(a, |(pkg, _)| pkg);
            let pb = b.split_once('@').map_or(b, |(pkg, _)| pkg);
            !pa.is_empty() && pa == pb
        }
        "winget" | "choco" | "appx" | "vscode-ext" => a.eq_ignore_ascii_case(b),
        _ => a == b,
    }
}

pub(crate) fn policy_ids_match(a: &str, b: &str) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b {
        return true;
    }
    match (parse_policy_id(a), parse_policy_id(b)) {
        (
            PolicyId::Package { manager: m1, spec: s1 },
            PolicyId::Package { manager: m2, spec: s2 },
        ) => m1 == m2 && specs_match(m1, s1, s2),
        (PolicyId::Other(left), PolicyId::Other(right)) => left == right,
        _ => false,
    }
}

pub fn exclude_tool(prefs: &mut Preferences, tool: &str) -> Result<()> {
    require_id(tool)?;
    if !prefs.excluded.iter().any(|id| policy_ids_match(id, tool)) {
        prefs.excluded.push(tool.to_owned());
        prefs.excluded.sort();
    }
    Ok(())
}

pub fn include_tool(prefs: &mut Preferences, tool: &str) -> Result<()> {
    require_id(tool)?;
    prefs.excluded.retain(|id| !policy_ids_match(id, tool));
    Ok(())
}

pub fn hold_tool(prefs: &mut Preferences, tool: &str, until: &str) -> Result<()> {
    require_id(tool)?;
    if parse_ymd(until).is_none() {
        return Err(AiupError::Usage("Use a valid hold date in YYYY-MM-DD format".into()));
    }
    prefs.holds.retain(|id, _| !policy_ids_match(id, tool));
    prefs.holds.insert(tool.to_owned(), until.to_owned());
    Ok(())
}

pub(crate) fn merge_hold(prefs: &mut Preferences, tool: &str, until: &str) -> Result<()> {
    require_id(tool)?;
    let Some(new_date) = parse_ymd(until) else {
        return Err(AiupError::Usage("Use a valid hold date in YYYY-MM-DD format".into()));
    };
    let best_existing = prefs
        .holds
        .iter()
        .filter(|(prev_id, _)| policy_ids_match(prev_id, tool))
        .filter_map(|(prev_id, prev_date)| {
            parse_ymd(prev_date).map(|date| (prev_id.clone(), prev_date.clone(), date))
        })
        .max_by_key(|(_, _, date)| *date);
    if let Some((best_id, best_until, best_date)) = best_existing {
        if best_date >= new_date {
            prefs.holds.retain(|id, _| id == &best_id || !policy_ids_match(id, tool));
            prefs.holds.insert(best_id, best_until);
            return Ok(());
        }
    }
    prefs.holds.retain(|id, _| !policy_ids_match(id, tool));
    prefs.holds.insert(tool.to_owned(), until.to_owned());
    Ok(())
}

pub fn unhold_tool(prefs: &mut Preferences, tool: &str) -> Result<()> {
    require_id(tool)?;
    prefs.holds.retain(|id, _| !policy_ids_match(id, tool));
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
    lines.extend(prefs.updaters.iter().map(|(tool, path)| format!("updater  {tool} {path}")));
    lines.extend(prefs.excluded.iter().map(|tool| format!("exclude  {tool}")));
    lines.extend(prefs.holds.iter().map(|(tool, until)| format!("hold     {tool} {until}")));
    lines.extend(prefs.groups.iter().map(|(name, tools)| format!("group    {name} {}", tools.join(" "))));
    lines.join("\n") + "\n"
}
