use std::collections::{HashMap, HashSet};

use crate::error::{AiupError, Result};
use crate::model::{CatalogEntry, CategoryDef, PlatformKind, PlatformTarget};

pub const VERSION_HEADER: &str = "# aiup-runtime-version:";
pub const LIFECYCLES: &[&str] = &["active", "maintenance", "sunset", "archived"];
pub const KINDS: &[&str] = &[
    "brew-formula",
    "brew-cask",
    "aiup-npm",
    "uv-tool",
    "curl-installer",
    "app",
    "special",
];
pub const PSEUDO_CATEGORIES: &[&str] = &["updates", "packages", "detected"];

pub const LINUX_CHANNEL_ORDER: &[&str] = &[
    "vendor", "script", "npm", "uv", "pipx", "cargo", "go", "pacman", "aur", "apt", "dnf", "brew",
    "flatpak", "snap", "nix",
];
pub const WINDOWS_CHANNEL_ORDER: &[&str] = &[
    "vendor", "script", "npm", "uv", "pipx", "cargo", "go", "winget", "scoop", "choco",
];

const LINUX_OTHER_PREFIXES: &[&str] = &[
    "npm", "uv", "pipx", "cargo", "go", "nix", "script", "vendor",
];
const WINDOWS_OTHER_PREFIXES: &[&str] = &["npm", "uv", "pipx", "cargo", "go", "script", "vendor"];

const LINUX_DATA_BASES: &[&str] = &[
    "~",
    "$XDG_CONFIG_HOME",
    "$XDG_DATA_HOME",
    "$XDG_STATE_HOME",
    "$XDG_CACHE_HOME",
];
const WINDOWS_DATA_BASES: &[&str] = &["%APPDATA%", "%LOCALAPPDATA%", "%USERPROFILE%"];

const PLATFORM_COLUMNS: usize = 15;
const META_COLUMNS: usize = 6;

#[derive(Debug, Clone)]
pub struct Catalog {
    pub version: String,
    pub categories: Vec<CategoryDef>,
    pub entries: Vec<CatalogEntry>,
    pub by_id: HashMap<String, usize>,
    pub by_alias: HashMap<String, String>,
}

impl Catalog {
    pub fn get(&self, id_or_alias: &str) -> Option<&CatalogEntry> {
        let id = self.resolve_id(id_or_alias)?;
        self.by_id.get(id).map(|&idx| &self.entries[idx])
    }

    pub fn resolve_id(&self, id_or_alias: &str) -> Option<&str> {
        if let Some(&idx) = self.by_id.get(id_or_alias) {
            return Some(self.entries[idx].id.as_str());
        }
        self.by_alias.get(id_or_alias).map(String::as_str)
    }

    pub fn category(&self, id: &str) -> Option<&CategoryDef> {
        self.categories.iter().find(|cat| cat.id == id)
    }

    pub fn tool_categories(&self) -> Vec<&CategoryDef> {
        self.categories
            .iter()
            .filter(|cat| !is_pseudo_category(&cat.id))
            .collect()
    }

    pub fn tools_in_category(&self, cat: &str) -> Vec<&CatalogEntry> {
        self.entries.iter().filter(|e| e.category == cat).collect()
    }

    pub fn all_for_platform(&self, platform: PlatformKind) -> Vec<&CatalogEntry> {
        match platform {
            PlatformKind::Linux => self
                .entries
                .iter()
                .filter(|e| !e.linux_targets.is_empty())
                .collect(),
            PlatformKind::Windows => self
                .entries
                .iter()
                .filter(|e| !e.windows_targets.is_empty())
                .collect(),
            _ => self.entries.iter().collect(),
        }
    }
}

pub fn is_pseudo_category(id: &str) -> bool {
    PSEUDO_CATEGORIES.contains(&id)
}

pub fn targets_for(entry: &CatalogEntry, platform: PlatformKind) -> &[PlatformTarget] {
    match platform {
        PlatformKind::Linux => &entry.linux_targets,
        PlatformKind::Windows => &entry.windows_targets,
        _ => &[],
    }
}

pub fn default_channel_for(entry: &CatalogEntry, platform: PlatformKind) -> &str {
    match platform {
        PlatformKind::Linux => {
            if !entry.linux_default.is_empty() {
                &entry.linux_default
            } else {
                entry
                    .linux_targets
                    .first()
                    .map(|t| t.channel.as_str())
                    .unwrap_or("")
            }
        }
        PlatformKind::Windows => {
            if !entry.windows_default.is_empty() {
                &entry.windows_default
            } else {
                entry
                    .windows_targets
                    .first()
                    .map(|t| t.channel.as_str())
                    .unwrap_or("")
            }
        }
        _ => entry.kind.as_str(),
    }
}

pub fn parse_all(
    manifest_tsv: &str,
    platforms_tsv: Option<&str>,
    categories_tsv: &str,
    tool_meta_tsv: &str,
    expected_version: Option<&str>,
) -> Result<Catalog> {
    let (version, manifest_rows) =
        parse_manifest(manifest_tsv, "macos/catalog/manifest.tsv", expected_version)?;
    let ids: HashSet<String> = manifest_rows.iter().map(|r| r.id.clone()).collect();

    let categories = parse_categories(categories_tsv, "catalog/categories.tsv")?;
    let known_categories: HashSet<&str> = categories.iter().map(|c| c.id.as_str()).collect();
    for row in &manifest_rows {
        if !known_categories.contains(row.category.as_str()) || is_pseudo_category(&row.category) {
            return Err(AiupError::Catalog(format!(
                "'{}' has category '{}', which is not in catalog/categories.tsv",
                row.id, row.category
            )));
        }
    }

    let mut platforms = match platforms_tsv {
        Some(text) => parse_platforms(text, "catalog/platforms.tsv", &version, &ids)?,
        None => HashMap::new(),
    };

    let mut meta = parse_tool_meta(tool_meta_tsv, "catalog/tool-meta.tsv", &ids)?;

    let mut entries = Vec::with_capacity(manifest_rows.len());
    let mut by_id = HashMap::with_capacity(manifest_rows.len());
    let mut by_alias = HashMap::new();

    for row in manifest_rows {
        let plat = platforms.remove(&row.id);
        let tool_meta = meta.remove(&row.id);

        let (linux_targets, windows_targets, linux_default, windows_default, notes) = match plat {
            Some(p) => (
                p.linux_targets,
                p.windows_targets,
                p.linux_default,
                p.windows_default,
                p.notes,
            ),
            None => (Vec::new(), Vec::new(), String::new(), String::new(), String::new()),
        };

        let (aliases, commands, processes, linux_data, windows_data) = match tool_meta {
            Some(m) => (m.aliases, m.commands, m.processes, m.linux_data, m.windows_data),
            None => (
                Vec::new(),
                // No tool-meta row: default command is the tool id, matching loader.py.
                vec![row.id.clone()],
                Vec::new(),
                Vec::new(),
                Vec::new(),
            ),
        };

        for alias in &aliases {
            by_alias.insert(alias.clone(), row.id.clone());
        }

        let idx = entries.len();
        by_id.insert(row.id.clone(), idx);
        entries.push(CatalogEntry {
            id: row.id,
            category: row.category,
            kind: row.kind,
            lifecycle: row.lifecycle,
            label: row.label,
            docs: row.docs,
            macos_package: row.macos_package,
            update_endpoint: row.update_endpoint,
            linux_targets,
            windows_targets,
            linux_default,
            windows_default,
            notes,
            aliases,
            commands,
            processes,
            linux_data,
            windows_data,
        });
    }

    Ok(Catalog {
        version,
        categories,
        entries,
        by_id,
        by_alias,
    })
}

struct ManifestRow {
    id: String,
    category: String,
    kind: String,
    lifecycle: String,
    label: String,
    docs: String,
    macos_package: String,
    update_endpoint: String,
}

struct PlatformRow {
    linux_targets: Vec<PlatformTarget>,
    windows_targets: Vec<PlatformTarget>,
    linux_default: String,
    windows_default: String,
    notes: String,
}

struct MetaRow {
    aliases: Vec<String>,
    commands: Vec<String>,
    processes: Vec<String>,
    linux_data: Vec<String>,
    windows_data: Vec<String>,
}

fn check_lf(text: &str, label: &str) -> Result<()> {
    if text.contains('\r') {
        return Err(AiupError::Catalog(format!(
            "{label} has Windows line endings (CR); it must use LF"
        )));
    }
    Ok(())
}

fn version_header(text: &str) -> Option<&str> {
    for line in text.split('\n') {
        if let Some(rest) = line.strip_prefix(VERSION_HEADER) {
            return Some(rest.trim());
        }
    }
    None
}

fn data_rows(text: &str) -> impl Iterator<Item = (usize, Vec<&str>)> {
    text.split('\n').enumerate().filter_map(|(idx, line)| {
        if line.trim().is_empty() || line.starts_with('#') {
            None
        } else {
            Some((idx + 1, line.split('\t').collect()))
        }
    })
}

fn fit_columns<'a>(
    mut cells: Vec<&'a str>,
    width: usize,
    optional_tail: usize,
    where_loc: &str,
) -> Result<Vec<&'a str>> {
    while cells.len() > width && cells.last() == Some(&"") {
        cells.pop();
    }
    if cells.len() > width {
        return Err(AiupError::Catalog(format!(
            "{where_loc}: {} columns, expected at most {width}",
            cells.len()
        )));
    }
    if cells.len() < width - optional_tail {
        return Err(AiupError::Catalog(format!(
            "{where_loc}: {} columns, expected at least {}",
            cells.len(),
            width - optional_tail
        )));
    }
    while cells.len() < width {
        cells.push("");
    }
    Ok(cells)
}

fn parse_manifest(
    text: &str,
    label: &str,
    expected_version: Option<&str>,
) -> Result<(String, Vec<ManifestRow>)> {
    check_lf(text, label)?;
    let found = version_header(text).unwrap_or("");
    if found.is_empty() {
        return Err(AiupError::Catalog(format!(
            "{label} is missing '{VERSION_HEADER}'"
        )));
    }
    if let Some(expected) = expected_version {
        if found != expected {
            return Err(AiupError::Catalog(format!(
                "{label} version '{found}' does not match aiup '{expected}'"
            )));
        }
    }

    let mut rows = Vec::new();
    let mut seen = HashSet::new();
    for (number, cells) in data_rows(text) {
        let where_loc = format!("{label} line {number}");
        let c = fit_columns(cells, 8, 2, &where_loc)?;
        let id = c[0];
        let category = c[1];
        let kind = c[2];
        let lifecycle = c[3];
        let tool_label = c[4];
        let docs = c[5];
        let macos_package = c[6];
        let update_endpoint = c[7];

        if !is_valid_id(id) {
            return Err(AiupError::Catalog(format!(
                "{where_loc}: unstable id '{id}'"
            )));
        }
        if !seen.insert(id.to_string()) {
            return Err(AiupError::Catalog(format!(
                "{where_loc}: id '{id}' repeats"
            )));
        }
        if category.is_empty() || kind.is_empty() || tool_label.is_empty() || docs.is_empty() {
            return Err(AiupError::Catalog(format!(
                "{where_loc}: row for '{id}' needs a category, kind, label and docs URL"
            )));
        }
        if !KINDS.contains(&kind) {
            return Err(AiupError::Catalog(format!(
                "{where_loc}: '{id}' has invalid kind '{kind}'"
            )));
        }
        if !docs.starts_with("https://") || docs.len() <= "https://".len() || docs.contains(' ') {
            return Err(AiupError::Catalog(format!(
                "{where_loc}: '{id}' has invalid docs URL '{docs}'"
            )));
        }
        if !LIFECYCLES.contains(&lifecycle) {
            return Err(AiupError::Catalog(format!(
                "{where_loc}: '{id}' has invalid lifecycle '{lifecycle}'"
            )));
        }
        rows.push(ManifestRow {
            id: id.to_string(),
            category: category.to_string(),
            kind: kind.to_string(),
            lifecycle: lifecycle.to_string(),
            label: tool_label.to_string(),
            docs: docs.to_string(),
            macos_package: macos_package.to_string(),
            update_endpoint: update_endpoint.to_string(),
        });
    }
    if rows.is_empty() {
        return Err(AiupError::Catalog(format!("{label} has no tools")));
    }
    Ok((found.to_string(), rows))
}

fn parse_categories(text: &str, label: &str) -> Result<Vec<CategoryDef>> {
    check_lf(text, label)?;
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for (number, cells) in data_rows(text) {
        let where_loc = format!("{label} line {number}");
        let c = fit_columns(cells, 5, 1, &where_loc)?;
        let id = c[0];
        if !is_valid_category_id(id) {
            return Err(AiupError::Catalog(format!(
                "{where_loc}: bad category id '{id}'"
            )));
        }
        if !seen.insert(id.to_string()) {
            return Err(AiupError::Catalog(format!(
                "{where_loc}: category '{id}' repeats"
            )));
        }
        let order: u32 = c[1].parse().map_err(|_| {
            AiupError::Catalog(format!(
                "{where_loc}: category '{id}' needs a numeric order and a name"
            ))
        })?;
        if c[2].is_empty() {
            return Err(AiupError::Catalog(format!(
                "{where_loc}: category '{id}' needs a numeric order and a name"
            )));
        }
        out.push(CategoryDef {
            id: id.to_string(),
            order,
            name: c[2].to_string(),
            emoji: c[3].to_string(),
            blurb: c[4].to_string(),
        });
    }
    out.sort_by(|a, b| a.order.cmp(&b.order).then_with(|| a.id.cmp(&b.id)));
    Ok(out)
}

fn parse_platforms(
    text: &str,
    label: &str,
    expected_version: &str,
    manifest_ids: &HashSet<String>,
) -> Result<HashMap<String, PlatformRow>> {
    check_lf(text, label)?;
    let found = version_header(text).unwrap_or("");
    if found != expected_version {
        return Err(AiupError::Catalog(format!(
            "{label} version '{found}' does not match aiup '{expected_version}'"
        )));
    }

    let mut out = HashMap::new();
    for (number, cells) in data_rows(text) {
        let where_loc = format!("{label} line {number}");
        let c = fit_columns(cells, PLATFORM_COLUMNS, 1, &where_loc)?;
        let tool = c[0];
        if !manifest_ids.contains(tool) {
            return Err(AiupError::Catalog(format!(
                "{where_loc}: id '{tool}' is not in manifest.tsv"
            )));
        }
        if out.contains_key(tool) {
            return Err(AiupError::Catalog(format!(
                "{where_loc}: id '{tool}' repeats"
            )));
        }

        let mut linux_targets = Vec::new();
        let mut windows_targets = Vec::new();

        parse_manager_cell(label, number, "linux_arch", 2, "pacman", c[1], &mut linux_targets)?;
        parse_manager_cell(label, number, "linux_apt", 3, "apt", c[2], &mut linux_targets)?;
        parse_manager_cell(label, number, "linux_dnf", 4, "dnf", c[3], &mut linux_targets)?;
        parse_manager_cell(label, number, "linux_flatpak", 5, "flatpak", c[4], &mut linux_targets)?;
        parse_manager_cell(label, number, "linux_snap", 6, "snap", c[5], &mut linux_targets)?;
        parse_manager_cell(label, number, "linux_brew", 7, "brew", c[6], &mut linux_targets)?;
        parse_other_cell(label, number, "linux_other", 8, "linux", c[7], &mut linux_targets)?;

        parse_manager_cell(
            label,
            number,
            "windows_winget",
            9,
            "winget",
            c[8],
            &mut windows_targets,
        )?;
        parse_manager_cell(
            label,
            number,
            "windows_scoop",
            10,
            "scoop",
            c[9],
            &mut windows_targets,
        )?;
        parse_manager_cell(
            label,
            number,
            "windows_choco",
            11,
            "choco",
            c[10],
            &mut windows_targets,
        )?;
        parse_other_cell(
            label,
            number,
            "windows_other",
            12,
            "windows",
            c[11],
            &mut windows_targets,
        )?;

        let linux_default = check_default(
            label,
            number,
            "linux_default",
            13,
            "linux",
            c[12],
            &linux_targets,
        )?;
        let windows_default = check_default(
            label,
            number,
            "windows_default",
            14,
            "windows",
            c[13],
            &windows_targets,
        )?;

        order_targets("linux", &mut linux_targets, &linux_default);
        order_targets("windows", &mut windows_targets, &windows_default);

        out.insert(
            tool.to_string(),
            PlatformRow {
                linux_targets,
                windows_targets,
                linux_default,
                windows_default,
                notes: c[14].to_string(),
            },
        );
    }

    if out.is_empty() {
        return Err(AiupError::Catalog(format!("{label} has no platform rows")));
    }
    Ok(out)
}

fn cell_error(
    label: &str,
    line: usize,
    column: &str,
    index: usize,
    message: impl Into<String>,
) -> AiupError {
    AiupError::Catalog(format!(
        "{label} line {line}, column {column} ({index}): {}",
        message.into()
    ))
}

fn split_cell<'a>(
    label: &str,
    line: usize,
    column: &str,
    index: usize,
    cell: &'a str,
) -> Result<Vec<&'a str>> {
    if has_ascii_control(cell) {
        return Err(cell_error(
            label,
            line,
            column,
            index,
            "control character in cell",
        ));
    }
    let parts: Vec<&str> = cell.split(';').collect();
    for &part in &parts {
        if part.is_empty() || part != part.trim() {
            return Err(cell_error(
                label,
                line,
                column,
                index,
                format!("empty target or stray space around ';' in '{cell}'"),
            ));
        }
    }
    Ok(parts)
}

fn parse_manager_cell(
    label: &str,
    line: usize,
    column: &str,
    index: usize,
    base_channel: &str,
    cell: &str,
    out: &mut Vec<PlatformTarget>,
) -> Result<()> {
    if cell.is_empty() {
        return Ok(());
    }
    for raw in split_cell(label, line, column, index, cell)? {
        let mut channel = base_channel;
        let (pkg_part, has_flag) = if let Some((pkg, flag)) = raw.split_once(' ') {
            if channel != "snap" || flag != "--classic" {
                return Err(cell_error(
                    label,
                    line,
                    column,
                    index,
                    format!("flag '{flag}' is not allowed here (only snap --classic)"),
                ));
            }
            (pkg, true)
        } else {
            (raw, false)
        };

        let value = if channel == "pacman" {
            if let Some(aur_pkg) = pkg_part.strip_prefix("aur:") {
                channel = "aur";
                aur_pkg
            } else {
                pkg_part
            }
        } else {
            pkg_part
        };

        if !is_valid_channel_value(channel, value) {
            return Err(cell_error(
                label,
                line,
                column,
                index,
                format!("'{value}' is not a valid {channel} target"),
            ));
        }

        let spec = if has_flag {
            format!("{value} --classic")
        } else {
            value.to_string()
        };
        out.push(PlatformTarget {
            channel: channel.to_string(),
            spec,
        });
    }
    Ok(())
}

fn parse_other_cell(
    label: &str,
    line: usize,
    column: &str,
    index: usize,
    os_name: &str,
    cell: &str,
    out: &mut Vec<PlatformTarget>,
) -> Result<()> {
    if cell.is_empty() {
        return Ok(());
    }
    let allowed = if os_name == "linux" {
        LINUX_OTHER_PREFIXES
    } else {
        WINDOWS_OTHER_PREFIXES
    };

    let mut script_count = 0usize;
    let mut vendor_count = 0usize;

    for raw in split_cell(label, line, column, index, cell)? {
        let Some((prefix, value)) = raw.split_once(':') else {
            return Err(cell_error(
                label,
                line,
                column,
                index,
                format!("'{raw}' needs a valid channel prefix"),
            ));
        };
        if !allowed.contains(&prefix) {
            return Err(cell_error(
                label,
                line,
                column,
                index,
                format!("'{raw}' has unsupported prefix '{prefix}:'"),
            ));
        }
        if value.is_empty() {
            return Err(cell_error(
                label,
                line,
                column,
                index,
                format!("'{raw}' has no value after the prefix"),
            ));
        }

        match prefix {
            "script" => {
                script_count += 1;
                check_script_url(label, line, column, index, os_name, value)?;
            }
            "vendor" => {
                vendor_count += 1;
                check_vendor_command(label, line, column, index, value)?;
            }
            other => {
                if !is_valid_channel_value(other, value) {
                    return Err(cell_error(
                        label,
                        line,
                        column,
                        index,
                        format!("'{value}' is not a valid {other} target"),
                    ));
                }
            }
        }

        out.push(PlatformTarget {
            channel: prefix.to_string(),
            spec: value.to_string(),
        });
    }

    if script_count > 1 || vendor_count > 1 {
        return Err(cell_error(
            label,
            line,
            column,
            index,
            "at most one script: and one vendor: target per cell",
        ));
    }

    Ok(())
}

fn check_script_url(
    label: &str,
    line: usize,
    column: &str,
    index: usize,
    os_name: &str,
    url: &str,
) -> Result<()> {
    let Some(rest) = url.strip_prefix("https://") else {
        return Err(cell_error(
            label,
            line,
            column,
            index,
            format!("script URL must be HTTPS: '{url}'"),
        ));
    };
    if rest.is_empty() || url.contains(' ') {
        return Err(cell_error(
            label,
            line,
            column,
            index,
            format!("script URL must be HTTPS: '{url}'"),
        ));
    }
    let host_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    if host_end == 0 {
        return Err(cell_error(
            label,
            line,
            column,
            index,
            format!("script URL must be HTTPS: '{url}'"),
        ));
    }
    if os_name == "windows" {
        let after_host = &rest[host_end..];
        let path_end = after_host.find(['?', '#']).unwrap_or(after_host.len());
        let path = &after_host[..path_end];
        if !path.to_ascii_lowercase().ends_with(".ps1") {
            return Err(cell_error(
                label,
                line,
                column,
                index,
                format!("Windows script URL must end in .ps1: '{url}'"),
            ));
        }
    }
    Ok(())
}

fn check_vendor_command(
    label: &str,
    line: usize,
    column: &str,
    index: usize,
    value: &str,
) -> Result<()> {
    let mut parts = value.split(' ');
    let Some(cmd) = parts.next() else {
        return Err(cell_error(
            label,
            line,
            column,
            index,
            format!("vendor command must start with a command name: '{value}'"),
        ));
    };
    if !is_valid_command(cmd) {
        return Err(cell_error(
            label,
            line,
            column,
            index,
            format!("vendor command must start with a command name: '{value}'"),
        ));
    }
    for word in parts {
        if word.is_empty()
            || !word.bytes().all(|b| {
                b.is_ascii_alphanumeric()
                    || matches!(
                        b,
                        b'.' | b'_' | b'/' | b'@' | b':' | b'=' | b'+' | b',' | b'~' | b'-'
                    )
            })
        {
            return Err(cell_error(
                label,
                line,
                column,
                index,
                format!("vendor command has an unsafe word '{word}'"),
            ));
        }
    }
    Ok(())
}

fn channel_order(os_name: &str) -> &'static [&'static str] {
    if os_name == "linux" {
        LINUX_CHANNEL_ORDER
    } else {
        WINDOWS_CHANNEL_ORDER
    }
}

fn channel_rank(os_name: &str, channel: &str) -> usize {
    let order = channel_order(os_name);
    order
        .iter()
        .position(|&c| c == channel)
        .unwrap_or(order.len())
}

fn check_default(
    label: &str,
    line: usize,
    column: &str,
    index: usize,
    os_name: &str,
    default: &str,
    targets: &[PlatformTarget],
) -> Result<String> {
    if default.is_empty() {
        return Ok(String::new());
    }
    if !channel_order(os_name).contains(&default) {
        return Err(cell_error(
            label,
            line,
            column,
            index,
            format!("'{default}' is not a {os_name} channel"),
        ));
    }
    if !targets.iter().any(|t| t.channel == default) {
        return Err(cell_error(
            label,
            line,
            column,
            index,
            format!("default '{default}' has no {os_name} target in this row"),
        ));
    }
    Ok(default.to_string())
}

fn order_targets(os_name: &str, targets: &mut [PlatformTarget], default: &str) {
    // Rust slice::sort_by_key is stable, preserving original order within a channel.
    targets.sort_by_key(|t| {
        let is_default = if !default.is_empty() && t.channel == default {
            0usize
        } else {
            1usize
        };
        (is_default, channel_rank(os_name, &t.channel))
    });
}

fn parse_tool_meta(
    text: &str,
    label: &str,
    manifest_ids: &HashSet<String>,
) -> Result<HashMap<String, MetaRow>> {
    check_lf(text, label)?;
    let mut out = HashMap::new();
    let mut alias_owner: HashMap<String, String> = HashMap::new();

    for (number, cells) in data_rows(text) {
        let where_loc = format!("{label} line {number}");
        let c = fit_columns(cells, META_COLUMNS, 5, &where_loc)?;
        let tool = c[0];
        if !manifest_ids.contains(tool) {
            return Err(AiupError::Catalog(format!(
                "{where_loc}: id '{tool}' is not in manifest.tsv"
            )));
        }
        if out.contains_key(tool) {
            return Err(AiupError::Catalog(format!(
                "{where_loc}: id '{tool}' repeats"
            )));
        }

        let aliases = parse_comma_list(c[1], is_valid_alias, "alias", &where_loc)?;
        for alias in &aliases {
            if manifest_ids.contains(alias) {
                return Err(AiupError::Catalog(format!(
                    "{where_loc}: alias '{alias}' is also a catalog id"
                )));
            }
            if let Some(prev) = alias_owner.get(alias) {
                return Err(AiupError::Catalog(format!(
                    "{where_loc}: alias '{alias}' already belongs to '{prev}'"
                )));
            }
            alias_owner.insert(alias.clone(), tool.to_string());
        }

        let commands = parse_comma_list(c[2], is_valid_command, "command", &where_loc)?;
        let processes = parse_comma_list(c[3], is_valid_process, "process name", &where_loc)?;
        let linux_data = parse_data_list("linux", c[4], &where_loc)?;
        let windows_data = parse_data_list("windows", c[5], &where_loc)?;

        out.insert(
            tool.to_string(),
            MetaRow {
                aliases,
                commands,
                processes,
                linux_data,
                windows_data,
            },
        );
    }
    Ok(out)
}

fn parse_comma_list(
    raw: &str,
    validator: fn(&str) -> bool,
    what: &str,
    where_loc: &str,
) -> Result<Vec<String>> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for item in raw.split(',') {
        if !validator(item) {
            return Err(AiupError::Catalog(format!(
                "{where_loc}: bad {what} '{item}' in '{raw}'"
            )));
        }
        out.push(item.to_string());
    }
    Ok(out)
}

fn parse_data_list(os_name: &str, raw: &str, where_loc: &str) -> Result<Vec<String>> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for item in raw.split(';') {
        validate_data_path(os_name, item, where_loc)?;
        out.push(item.to_string());
    }
    Ok(out)
}

fn validate_data_path(os_name: &str, raw: &str, where_loc: &str) -> Result<()> {
    if has_ascii_control(raw) {
        return Err(AiupError::Catalog(format!(
            "{where_loc}: bad {os_name} data path '{raw}': control character in path"
        )));
    }
    let (bases, is_windows) = match os_name {
        "linux" => (LINUX_DATA_BASES, false),
        "windows" => (WINDOWS_DATA_BASES, true),
        _ => {
            return Err(AiupError::Catalog(format!(
                "{where_loc}: unknown OS '{os_name}'"
            )));
        }
    };
    let rest = bases.iter().find_map(|base| {
        let after = raw.strip_prefix(base)?;
        let first = after.bytes().next()?;
        let valid_sep = if is_windows {
            first == b'\\' || first == b'/'
        } else {
            first == b'/'
        };
        if valid_sep { Some(&after[1..]) } else { None }
    });
    let Some(rest) = rest else {
        return Err(AiupError::Catalog(format!(
            "{where_loc}: bad {os_name} data path '{raw}': invalid base folder"
        )));
    };
    if rest.contains('$') || rest.contains('%') {
        return Err(AiupError::Catalog(format!(
            "{where_loc}: bad {os_name} data path '{raw}': only the base folder variables are expanded"
        )));
    }
    if is_windows && rest.contains(':') {
        return Err(AiupError::Catalog(format!(
            "{where_loc}: bad {os_name} data path '{raw}': ':' is not allowed after the base folder"
        )));
    }
    let parts: Vec<&str> = if is_windows {
        rest.split(['\\', '/']).collect()
    } else {
        rest.split('/').collect()
    };
    if parts.is_empty() || parts.iter().any(|&p| p.is_empty() || p == "." || p == "..") {
        return Err(AiupError::Catalog(format!(
            "{where_loc}: bad {os_name} data path '{raw}': path must name something below its base, without '.', '..' or empty parts"
        )));
    }
    Ok(())
}

fn has_ascii_control(s: &str) -> bool {
    s.bytes().any(|b| b <= 0x1f || b == 0x7f)
}

fn is_lower_alnum(b: u8) -> bool {
    b.is_ascii_lowercase() || b.is_ascii_digit()
}

fn is_valid_id(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    is_lower_alnum(bytes[0])
        && is_lower_alnum(bytes[bytes.len() - 1])
        && bytes.iter().all(|&b| is_lower_alnum(b) || b == b'-')
}

fn is_valid_category_id(s: &str) -> bool {
    let check_part = |part: &str, require_start_alnum: bool| -> bool {
        let bytes = part.as_bytes();
        if bytes.is_empty() {
            return false;
        }
        if require_start_alnum && !is_lower_alnum(bytes[0]) {
            return false;
        }
        bytes.iter().all(|&b| is_lower_alnum(b) || b == b'-')
    };
    if let Some((a, b)) = s.split_once('/') {
        !b.contains('/') && check_part(a, true) && check_part(b, false)
    } else {
        check_part(s, true)
    }
}

fn is_valid_alias(s: &str) -> bool {
    let bytes = s.as_bytes();
    !bytes.is_empty()
        && is_lower_alnum(bytes[0])
        && bytes
            .iter()
            .all(|&b| is_lower_alnum(b) || matches!(b, b'.' | b'_' | b'-'))
}

fn is_valid_command(s: &str) -> bool {
    let bytes = s.as_bytes();
    !bytes.is_empty()
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
}

fn is_valid_process(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    let last = bytes[bytes.len() - 1];
    if !(last.is_ascii_alphanumeric() || matches!(last, b'.' | b'_' | b'+' | b'-')) {
        return false;
    }
    bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'.' | b'_' | b'+' | b'-'))
}

fn is_valid_channel_value(channel: &str, value: &str) -> bool {
    let b = value.as_bytes();
    if b.is_empty() {
        return false;
    }
    match channel {
        "pacman" => {
            let pkg = if let Some((repo, rest)) = value.split_once('/') {
                let rb = repo.as_bytes();
                if rb.is_empty()
                    || !is_lower_alnum(rb[0])
                    || !rb
                        .iter()
                        .all(|&c| is_lower_alnum(c) || matches!(c, b'.' | b'_' | b'-'))
                {
                    return false;
                }
                rest
            } else {
                value
            };
            is_valid_aur(pkg)
        }
        "aur" => is_valid_aur(value),
        "apt" => {
            b.len() >= 2
                && is_lower_alnum(b[0])
                && b.iter()
                    .all(|&c| is_lower_alnum(c) || matches!(c, b'.' | b'+' | b'-'))
        }
        "dnf" => is_valid_command(value),
        "flatpak" => {
            let app_id = if let Some((remote, rest)) = value.split_once(':') {
                let rb = remote.as_bytes();
                if rb.is_empty()
                    || !rb[0].is_ascii_alphanumeric()
                    || !rb
                        .iter()
                        .all(|&c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
                {
                    return false;
                }
                rest
            } else {
                value
            };
            let mut segs = app_id.split('.');
            let Some(first) = segs.next() else {
                return false;
            };
            let fb = first.as_bytes();
            if fb.is_empty()
                || !(fb[0].is_ascii_alphabetic() || fb[0] == b'_')
                || !fb
                    .iter()
                    .all(|&c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
            {
                return false;
            }
            let mut count = 0usize;
            for seg in segs {
                count += 1;
                if seg.is_empty()
                    || !seg
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
                {
                    return false;
                }
            }
            count >= 1
        }
        "snap" => {
            is_lower_alnum(b[0]) && b.iter().all(|&c| is_lower_alnum(c) || c == b'-')
        }
        "brew" => {
            let parts: Vec<&str> = value.split('/').collect();
            let check_tap = |p: &str| {
                let pb = p.as_bytes();
                !pb.is_empty()
                    && pb[0].is_ascii_alphanumeric()
                    && pb
                        .iter()
                        .all(|&c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-'))
            };
            let formula = match parts.as_slice() {
                [only] => *only,
                [owner, tap, name] => {
                    if !check_tap(owner) || !check_tap(tap) {
                        return false;
                    }
                    *name
                }
                _ => return false,
            };
            let fb = formula.as_bytes();
            !fb.is_empty()
                && is_lower_alnum(fb[0])
                && fb
                    .iter()
                    .all(|&c| is_lower_alnum(c) || matches!(c, b'@' | b'+' | b'_' | b'.' | b'-'))
        }
        "winget" => {
            if let Some(store_id) = value.strip_prefix("msstore:") {
                return !store_id.is_empty() && store_id.bytes().all(|c| c.is_ascii_alphanumeric());
            }
            let mut segs = value.split('.');
            let Some(first) = segs.next() else {
                return false;
            };
            let fb = first.as_bytes();
            if fb.is_empty()
                || !fb[0].is_ascii_alphanumeric()
                || !fb
                    .iter()
                    .all(|&c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'+' | b'-'))
            {
                return false;
            }
            let mut count = 0usize;
            for seg in segs {
                count += 1;
                if seg.is_empty()
                    || !seg
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'+' | b'-'))
                {
                    return false;
                }
            }
            count >= 1
        }
        "scoop" => {
            let Some((bucket, pkg)) = value.split_once('/') else {
                return false;
            };
            if pkg.contains('/') {
                return false;
            }
            let bb = bucket.as_bytes();
            let pb = pkg.as_bytes();
            !bb.is_empty()
                && bb[0].is_ascii_alphanumeric()
                && bb
                    .iter()
                    .all(|&c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
                && !pb.is_empty()
                && pb[0].is_ascii_alphanumeric()
                && pb.iter().all(|&c| {
                    c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'@' | b'+' | b'-')
                })
        }
        "choco" => {
            b[0].is_ascii_alphanumeric()
                && b.iter()
                    .all(|&c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
        }
        "npm" => {
            let check_npm_seg = |s: &str| {
                let sb = s.as_bytes();
                !sb.is_empty()
                    && is_lower_alnum(sb[0])
                    && sb
                        .iter()
                        .all(|&c| is_lower_alnum(c) || matches!(c, b'.' | b'_' | b'~' | b'-'))
            };
            if let Some(rest) = value.strip_prefix('@') {
                let Some((scope, pkg)) = rest.split_once('/') else {
                    return false;
                };
                !pkg.contains('/') && check_npm_seg(scope) && check_npm_seg(pkg)
            } else {
                !value.contains('/') && check_npm_seg(value)
            }
        }
        "uv" | "pipx" => {
            let base = if let Some(stripped) = value.strip_suffix(']') {
                let Some((name, extras)) = stripped.split_once('[') else {
                    return false;
                };
                if extras.is_empty()
                    || !extras.bytes().all(|c| {
                        c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b',' | b'-')
                    })
                {
                    return false;
                }
                name
            } else {
                value
            };
            let bb = base.as_bytes();
            !bb.is_empty()
                && bb[0].is_ascii_alphanumeric()
                && bb[bb.len() - 1].is_ascii_alphanumeric()
                && bb
                    .iter()
                    .all(|&c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
        }
        "cargo" => {
            b[0].is_ascii_alphanumeric()
                && b.iter()
                    .all(|&c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
        }
        "go" => {
            let Some((host, path)) = value.split_once('/') else {
                return false;
            };
            let hb = host.as_bytes();
            if hb.is_empty()
                || !is_lower_alnum(hb[0])
                || !hb
                    .iter()
                    .all(|&c| is_lower_alnum(c) || matches!(c, b'.' | b'-'))
            {
                return false;
            }
            let Some((_, tld)) = host.rsplit_once('.') else {
                return false;
            };
            if tld.len() < 2 || !tld.bytes().all(|c| c.is_ascii_lowercase()) {
                return false;
            }
            if path.is_empty() {
                return false;
            }
            path.split('/').all(|seg| {
                !seg.is_empty()
                    && seg.bytes().all(|c| {
                        c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'~' | b'-')
                    })
            })
        }
        "nix" => {
            (b[0].is_ascii_alphanumeric() || b[0] == b'_')
                && b.iter()
                    .all(|&c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'+' | b'-'))
        }
        _ => false,
    }
}

fn is_valid_aur(value: &str) -> bool {
    let b = value.as_bytes();
    !b.is_empty()
        && (is_lower_alnum(b[0]) || matches!(b[0], b'@' | b'_' | b'+'))
        && b.iter()
            .all(|&c| is_lower_alnum(c) || matches!(c, b'@' | b'.' | b'_' | b'+' | b'-'))
}
