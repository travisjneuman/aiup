use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use regex_lite::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{AiupError, Result};
use crate::model::PlatformKind;
use crate::paths::Paths;

pub const RECIPES_FILE: &str = "recipes.conf";
pub const APPROVALS_FILE: &str = "recipes-approved.json";
pub const APPROVALS_SCHEMA: &str = "aiup-recipes-approved-v1";
pub const RECIPE_PREFIX: &str = "usr:";
pub const RECIPE_CHANNEL: &str = "recipe";

pub const MAX_FILE_BYTES: usize = 64 * 1024;
pub const MAX_RECIPES: usize = 100;
pub const MAX_LINE_CHARS: usize = 1024;
pub const MAX_LABEL_CHARS: usize = 60;
pub const MAX_PATTERN_CHARS: usize = 200;
pub const MAX_VERSION_CHARS: usize = 100;
pub const OUTPUT_LIMIT: usize = 64 * 1024;
pub const READ_TIMEOUT_SECS: u32 = 30;
pub const DEFAULT_TIMEOUT_SECS: u32 = 900;
pub const MAX_TIMEOUT_SECS: u32 = 3600;

pub const BANNED_WRAPPERS: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "dash",
    "ksh",
    "mksh",
    "fish",
    "csh",
    "tcsh",
    "busybox",
    "env",
    "sudo",
    "doas",
    "su",
    "pkexec",
    "runas",
    "cmd",
    "powershell",
    "pwsh",
    "osascript",
    "xargs",
    "nohup",
    "setsid",
    "nice",
    "timeout",
    "stdbuf",
];

const WRAPPER_SUFFIXES: &[&str] = &[".exe", ".cmd", ".bat", ".ps1"];
const ALLOWED_KEYS: &[&str] = &[
    "label",
    "os",
    "present",
    "version",
    "match",
    "latest",
    "latest-match",
    "update",
    "sudo",
    "timeout",
];
const REQUIRED_KEYS: &[&str] = &["label", "os", "present", "version", "match", "update"];
const COMMAND_KEYS: &[&str] = &["version", "latest", "update"];
const VALID_OS_NAMES: &[&str] = &["linux", "windows", "macos"];

const WINDOWS_SUDO_ERROR: &str = "sudo is not available on Windows; run aiup elevated instead";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recipe {
    pub id: String,
    pub line: usize,
    pub label: String,
    pub os_list: Vec<String>,
    pub present: String,
    pub version: Vec<String>,
    pub match_pattern: String,
    pub latest: Option<Vec<String>>,
    pub latest_match: Option<String>,
    pub update: Vec<String>,
    pub sudo: bool,
    pub timeout: u32,
}

impl Recipe {
    pub fn item_id(&self) -> String {
        format!("{RECIPE_PREFIX}{}", self.id)
    }

    pub fn compile_match(&self) -> Result<Regex> {
        validate_pattern(&self.match_pattern)
            .map_err(|reason| AiupError::Catalog(format!("match {reason}")))
    }

    pub fn compile_latest_match(&self) -> Result<Option<Regex>> {
        match self.latest_match.as_deref() {
            Some(pat) => validate_pattern(pat)
                .map(Some)
                .map_err(|reason| AiupError::Catalog(format!("latest-match {reason}"))),
            None => Ok(None),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecipeStatus {
    Off,
    New,
    Changed,
    Approved,
    Error(String),
    OtherOs,
}

impl fmt::Display for RecipeStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RecipeStatus::Off => f.write_str("off"),
            RecipeStatus::New => f.write_str("new"),
            RecipeStatus::Changed => f.write_str("changed"),
            RecipeStatus::Approved => f.write_str("approved"),
            RecipeStatus::Error(reason) => write!(f, "error: {reason}"),
            RecipeStatus::OtherOs => f.write_str("other OS"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecipeEntry {
    pub id: String,
    pub recipe: Option<Recipe>,
    pub raw_block: String,
    pub digest: String,
    pub status: RecipeStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecipeApprovals {
    pub schema: String,
    pub approved: BTreeMap<String, String>,
}

impl Default for RecipeApprovals {
    fn default() -> Self {
        Self {
            schema: APPROVALS_SCHEMA.to_string(),
            approved: BTreeMap::new(),
        }
    }
}

pub fn valid_recipe_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.is_empty() || bytes.len() > 40 {
        return false;
    }
    let is_lower_alnum = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    is_lower_alnum(bytes[0]) && bytes.iter().all(|&b| is_lower_alnum(b) || b == b'-')
}

pub fn recipe_id_of(item_id: &str) -> Option<&str> {
    let rest = item_id.strip_prefix(RECIPE_PREFIX)?;
    if valid_recipe_id(rest) {
        Some(rest)
    } else {
        None
    }
}

pub fn platform_os_key(platform: PlatformKind) -> &'static str {
    match platform {
        PlatformKind::Linux => "linux",
        PlatformKind::Windows => "windows",
        _ => "macos",
    }
}

pub fn canonical_block_digest(lines: &[&str]) -> (String, String) {
    let mut raw_block = String::new();
    for line in lines {
        raw_block.push_str(line);
        raw_block.push('\n');
    }
    let digest = sha256_hex(raw_block.as_bytes());
    (raw_block, digest)
}

pub fn load_recipes(
    paths: &Paths,
    platform: PlatformKind,
    enabled: bool,
) -> Result<Vec<RecipeEntry>> {
    let path = paths.recipes_file();
    let bytes = match read_file_safely(&path) {
        Ok(Some(data)) => data,
        Ok(None) => return Ok(Vec::new()),
        Err(reason) => {
            return Err(AiupError::Catalog(format!(
                "Recipe file not used: {reason} ({}).",
                path.display()
            )));
        }
    };
    let text = String::from_utf8(bytes).map_err(|_| {
        AiupError::Catalog(format!(
            "Recipe file not used: it is not UTF-8 text ({}).",
            path.display()
        ))
    })?;
    let approvals = load_approvals(paths).unwrap_or_default();
    let mut entries = parse_recipes(&text, platform, &approvals, enabled).map_err(|err| {
        match err {
            AiupError::Catalog(reason) => AiupError::Catalog(format!(
                "Recipe file not used: {reason} ({}).",
                path.display()
            )),
            other => other,
        }
    })?;
    for entry in &mut entries {
        check_present_programs(entry, platform);
    }
    Ok(entries)
}

pub fn parse_recipes(
    text: &str,
    platform: PlatformKind,
    approvals: &RecipeApprovals,
    enabled: bool,
) -> Result<Vec<RecipeEntry>> {
    if text.contains('\0') {
        return Err(AiupError::Catalog("it is not UTF-8 text".to_string()));
    }

    let stripped = text.strip_prefix('\u{feff}').unwrap_or(text);
    let normalized = stripped.replace("\r\n", "\n");
    let mut lines: Vec<&str> = normalized.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }

    for (idx, line) in lines.iter().enumerate() {
        let number = idx + 1;
        if !line.is_ascii()
            && line
                .chars()
                .any(|c| is_unicode_format_char(c) || c == '\u{2028}' || c == '\u{2029}')
        {
            return Err(AiupError::Catalog(format!(
                "line {number} has hidden or direction-changing characters"
            )));
        }
    }

    struct RawBlock<'a> {
        id: String,
        line: usize,
        lines: Vec<(usize, &'a str)>,
    }

    let mut blocks: Vec<RawBlock<'_>> = Vec::new();
    for (idx, &raw) in lines.iter().enumerate() {
        let number = idx + 1;
        if raw.chars().count() > MAX_LINE_CHARS {
            return Err(AiupError::Catalog(format!(
                "line {number} is longer than {MAX_LINE_CHARS} characters"
            )));
        }
        let line = trim_trailing_ws(raw);
        if is_skipped_line(line) {
            continue;
        }
        let trimmed = line.trim_matches([' ', '\t']);
        if trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() >= 2 {
            let recipe_id = &trimmed[1..trimmed.len() - 1];
            if !valid_recipe_id(recipe_id) {
                return Err(AiupError::Catalog(format!(
                    "line {number}: [{}] is not a valid recipe ID",
                    shown_snippet(recipe_id)
                )));
            }
            blocks.push(RawBlock {
                id: recipe_id.to_string(),
                line: number,
                lines: vec![(number, line)],
            });
            if blocks.len() > MAX_RECIPES {
                return Err(AiupError::Catalog(format!(
                    "it holds more than {MAX_RECIPES} recipes"
                )));
            }
            continue;
        }
        let Some(current) = blocks.last_mut() else {
            return Err(AiupError::Catalog(format!(
                "line {number} comes before the first [ID] header"
            )));
        };
        current.lines.push((number, line));
    }

    let mut counts: HashMap<String, usize> = HashMap::new();
    for block in &blocks {
        *counts.entry(block.id.clone()).or_insert(0) += 1;
    }

    let mut entries = Vec::with_capacity(blocks.len());
    for block in blocks {
        let block_lines: Vec<&str> = block.lines.iter().map(|&(_, l)| l).collect();
        let (raw_block, digest) = canonical_block_digest(&block_lines);
        if counts.get(&block.id).copied().unwrap_or(0) > 1 {
            entries.push(RecipeEntry {
                id: block.id.clone(),
                recipe: None,
                raw_block,
                digest,
                status: RecipeStatus::Error(format!(
                    "line {}: the ID {} is used more than once",
                    block.line, block.id
                )),
            });
            continue;
        }
        let entry = build_recipe_entry(
            &block.id,
            block.line,
            raw_block,
            digest,
            &block.lines[1..],
            platform,
            approvals,
            enabled,
        );
        entries.push(entry);
    }

    Ok(entries)
}

#[allow(clippy::too_many_arguments)]
fn build_recipe_entry(
    recipe_id: &str,
    header_line: usize,
    raw_block: String,
    digest: String,
    body: &[(usize, &str)],
    platform: PlatformKind,
    approvals: &RecipeApprovals,
    enabled: bool,
) -> RecipeEntry {
    let mut values: HashMap<&str, (usize, &str)> = HashMap::new();
    let mut first_error: Option<String> = None;

    for &(line_number, line) in body {
        let trimmed = line.trim_start_matches([' ', '\t']);
        let (key, value) = split_key_value(trimmed);
        // Keep reading all lines after an error so a later os line can mark
        // this recipe as belonging to another OS (matching recipes.py).
        let reason = if !ALLOWED_KEYS.contains(&key) {
            Some(format!("unknown key {}", shown_snippet(key)))
        } else if values.contains_key(key) {
            Some(format!("{key} is set twice"))
        } else if value.is_empty() {
            Some(format!("{key} needs a value"))
        } else {
            values.insert(key, (line_number, value));
            None
        };
        if let Some(msg) = reason {
            if first_error.is_none() {
                first_error = Some(format!("line {line_number}: {msg}"));
            }
        }
    }

    let mut os_list = Vec::new();
    if let Some(&(os_line, os_raw)) = values.get("os") {
        match parse_os_list(os_raw) {
            Ok(list) => {
                let current_os = platform_os_key(platform);
                if !list.iter().any(|name| name == current_os) {
                    return RecipeEntry {
                        id: recipe_id.to_string(),
                        recipe: None,
                        raw_block,
                        digest,
                        status: RecipeStatus::OtherOs,
                    };
                }
                os_list = list;
            }
            Err(reason) => {
                return refused_entry(recipe_id, raw_block, digest, os_line, &reason);
            }
        }
    }

    if let Some(err) = first_error {
        return RecipeEntry {
            id: recipe_id.to_string(),
            recipe: None,
            raw_block,
            digest,
            status: RecipeStatus::Error(err),
        };
    }

    for &req in REQUIRED_KEYS {
        if !values.contains_key(req) {
            return refused_entry(
                recipe_id,
                raw_block,
                digest,
                header_line,
                &format!("{req} is missing"),
            );
        }
    }

    if let Some(&(line, _)) = values.get("latest") {
        if !values.contains_key("latest-match") {
            return refused_entry(
                recipe_id,
                raw_block,
                digest,
                line,
                "latest needs latest-match",
            );
        }
    }
    if let Some(&(line, _)) = values.get("latest-match") {
        if !values.contains_key("latest") {
            return refused_entry(
                recipe_id,
                raw_block,
                digest,
                line,
                "latest-match needs latest",
            );
        }
    }

    let (label_line, label) = values["label"];
    if label.chars().count() > MAX_LABEL_CHARS || has_control_char(label) {
        return refused_entry(
            recipe_id,
            raw_block,
            digest,
            label_line,
            &format!("label must be 1 to {MAX_LABEL_CHARS} printable characters"),
        );
    }

    let (present_line, present) = values["present"];
    if has_control_char(present) || !is_absolute_path(present, platform) {
        return refused_entry(
            recipe_id,
            raw_block,
            digest,
            present_line,
            "present must be an absolute path",
        );
    }

    let mut commands: HashMap<&str, Vec<String>> = HashMap::new();
    for &key in COMMAND_KEYS {
        if let Some(&(line, raw_cmd)) = values.get(key) {
            match split_command(raw_cmd, platform) {
                Ok(argv) => {
                    commands.insert(key, argv);
                }
                Err(reason) => {
                    return refused_entry(
                        recipe_id,
                        raw_block,
                        digest,
                        line,
                        &format!("{key} {reason}"),
                    );
                }
            }
        }
    }

    for key in ["match", "latest-match"] {
        if let Some(&(line, pat)) = values.get(key) {
            if let Err(reason) = validate_pattern(pat) {
                return refused_entry(
                    recipe_id,
                    raw_block,
                    digest,
                    line,
                    &format!("{key} {reason}"),
                );
            }
        }
    }

    let mut sudo = false;
    if let Some(&(line, val)) = values.get("sudo") {
        match val {
            "yes" => {
                if matches!(platform, PlatformKind::Windows) {
                    return refused_entry(recipe_id, raw_block, digest, line, WINDOWS_SUDO_ERROR);
                }
                sudo = true;
            }
            "no" => sudo = false,
            _ => {
                return refused_entry(
                    recipe_id,
                    raw_block,
                    digest,
                    line,
                    "sudo must be yes or no",
                );
            }
        }
    }

    let mut timeout = DEFAULT_TIMEOUT_SECS;
    if let Some(&(line, val)) = values.get("timeout") {
        let valid_digits = !val.is_empty() && val.len() <= 4 && val.bytes().all(|b| b.is_ascii_digit());
        let parsed = if valid_digits {
            val.parse::<u32>().ok()
        } else {
            None
        };
        match parsed {
            Some(secs) if (1..=MAX_TIMEOUT_SECS).contains(&secs) => timeout = secs,
            _ => {
                return refused_entry(
                    recipe_id,
                    raw_block,
                    digest,
                    line,
                    &format!("timeout must be a number of seconds from 1 to {MAX_TIMEOUT_SECS}"),
                );
            }
        }
    }

    let status = compute_status(recipe_id, &digest, approvals, enabled);
    let recipe = Recipe {
        id: recipe_id.to_string(),
        line: header_line,
        label: label.to_string(),
        os_list,
        present: present.to_string(),
        version: commands.remove("version").unwrap_or_default(),
        match_pattern: values["match"].1.to_string(),
        latest: commands.remove("latest"),
        latest_match: values.get("latest-match").map(|&(_, v)| v.to_string()),
        update: commands.remove("update").unwrap_or_default(),
        sudo,
        timeout,
    };

    RecipeEntry {
        id: recipe_id.to_string(),
        recipe: Some(recipe),
        raw_block,
        digest,
        status,
    }
}

pub fn check_present_programs(entry: &mut RecipeEntry, platform: PlatformKind) {
    let failure = {
        let Some(recipe) = entry.recipe.as_ref() else {
            return;
        };
        if !Path::new(&recipe.present).exists() {
            return;
        }
        let checks: [(&str, Option<&str>); 3] = [
            ("version", recipe.version.first().map(String::as_str)),
            (
                "latest",
                recipe
                    .latest
                    .as_ref()
                    .and_then(|v| v.first().map(String::as_str)),
            ),
            ("update", recipe.update.first().map(String::as_str)),
        ];
        let mut found = None;
        for (key, prog) in checks {
            if let Some(prog_path) = prog {
                if let Some(reason) = check_program_path(prog_path, platform) {
                    found = Some(format!("line {}: {key} {reason}", recipe.line));
                    break;
                }
            }
        }
        found
    };
    if let Some(err) = failure {
        entry.recipe = None;
        entry.status = RecipeStatus::Error(err);
    }
}

pub fn check_program_path(path: &str, platform: PlatformKind) -> Option<String> {
    let p = Path::new(path);
    if !p.is_file() {
        return Some(format!("names a program that does not exist: {path}"));
    }
    if let Ok(real) = fs::canonicalize(p) {
        let real_str = real.to_string_lossy();
        let name = base_name(&real_str, platform);
        if BANNED_WRAPPERS.contains(&name.as_str()) {
            return Some(format!("names a link to a shell or a wrapper: {path}"));
        }
    }
    None
}

pub fn split_command(
    value: &str,
    platform: PlatformKind,
) -> std::result::Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let mut quoted = false;

    for ch in value.chars() {
        if ch == '"' {
            quoted = !quoted;
            in_word = true;
            continue;
        }
        if (ch == ' ' || ch == '\t') && !quoted {
            if in_word {
                words.push(std::mem::take(&mut current));
                in_word = false;
            }
            continue;
        }
        current.push(ch);
        in_word = true;
    }

    if quoted {
        return Err("has a double quote that is not closed".to_string());
    }
    if in_word {
        words.push(current);
    }
    if words.is_empty() {
        return Err("is empty".to_string());
    }
    if words.iter().any(|w| has_control_char(w)) {
        return Err("has a control character".to_string());
    }
    if !is_absolute_path(&words[0], platform) {
        return Err("must start with an absolute path to a program".to_string());
    }
    let name = base_name(&words[0], platform);
    if BANNED_WRAPPERS.contains(&name.as_str()) {
        return Err(format!(
            "must not start with a shell or a wrapper such as {name}"
        ));
    }
    Ok(words)
}

pub fn validate_pattern(pattern: &str) -> std::result::Result<Regex, String> {
    if pattern.len() > MAX_PATTERN_CHARS {
        return Err(format!("is longer than {MAX_PATTERN_CHARS} characters"));
    }
    if has_control_char(pattern) {
        return Err("has a control character".to_string());
    }
    if !pattern.is_ascii() {
        return Err("must use only ASCII characters".to_string());
    }
    if pattern.contains('|') {
        return Err("uses alternation, which is not allowed".to_string());
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Prev {
        Start,
        Atom,
        Repeat,
        Open,
        Anchor,
    }

    let bytes = pattern.as_bytes();
    let size = bytes.len();
    let mut groups = 0usize;
    let mut depth = 0usize;
    let mut previous = Prev::Start;
    let mut i = 0usize;

    while i < size {
        let ch = bytes[i];
        match ch {
            b'\\' => {
                if i + 1 >= size {
                    return Err("ends with a backslash".to_string());
                }
                let next = bytes[i + 1];
                if !matches!(
                    next,
                    b'.' | b'-' | b'+' | b'(' | b')' | b'[' | b']' | b'\\'
                ) {
                    return Err(format!(
                        "uses an escape that is not allowed: \\{}",
                        next as char
                    ));
                }
                i += 2;
                previous = Prev::Atom;
            }
            b'[' => {
                let Some(end) = bracket_end(bytes, i) else {
                    return Err("has a bracket expression that is not allowed or not closed"
                        .to_string());
                };
                if !bracket_ranges_ok(&pattern[i + 1..end]) {
                    return Err("has a bracket expression that is not allowed or not closed"
                        .to_string());
                }
                i = end + 1;
                previous = Prev::Atom;
            }
            b'(' => {
                if bytes.get(i + 1) == Some(&b'?') {
                    return Err("uses (? syntax, which is not allowed".to_string());
                }
                groups += 1;
                depth += 1;
                previous = Prev::Open;
                i += 1;
            }
            b')' => {
                if depth == 0 {
                    return Err("has a ) without a (".to_string());
                }
                if previous == Prev::Open {
                    return Err("has an empty group".to_string());
                }
                depth -= 1;
                previous = Prev::Atom;
                i += 1;
            }
            b'*' | b'+' | b'?' => {
                if previous != Prev::Atom {
                    return Err(format!(
                        "has a {} that does not follow something to repeat",
                        ch as char
                    ));
                }
                previous = Prev::Repeat;
                i += 1;
            }
            b'{' => {
                let Some((low, high, next_i)) = parse_repeat_brace(bytes, i) else {
                    return Err(
                        "has a { that is not a repeat count such as {2} or {1,3}".to_string()
                    );
                };
                if previous != Prev::Atom {
                    return Err(
                        "has a repeat count that does not follow something to repeat".to_string(),
                    );
                }
                if high > 255 || low > high {
                    return Err("has a repeat count outside 0 to 255".to_string());
                }
                previous = Prev::Repeat;
                i = next_i;
            }
            b'^' | b'$' => {
                previous = Prev::Anchor;
                i += 1;
            }
            _ => {
                previous = Prev::Atom;
                i += 1;
            }
        }
    }

    if depth != 0 {
        return Err("has a ( without a )".to_string());
    }
    if groups != 1 {
        return Err("must have exactly one ( ) group".to_string());
    }

    Regex::new(pattern).map_err(|err| format!("is not a valid pattern: {err}"))
}

pub fn extract_version(stdout: &str, stderr: &str, pattern: &str) -> Option<String> {
    let re = validate_pattern(pattern).ok()?;
    let mut combined = String::with_capacity(stdout.len() + stderr.len() + 1);
    combined.push_str(stdout);
    if !stdout.is_empty() && !stdout.ends_with('\n') {
        combined.push('\n');
    }
    combined.push_str(stderr);
    let capped = truncate_utf8(&combined, OUTPUT_LIMIT);
    let normalized = capped.replace("\r\n", "\n");
    for line in normalized.split('\n') {
        if let Some(caps) = re.captures(line) {
            if let Some(m) = caps.get(1) {
                let cleaned: String = m
                    .as_str()
                    .chars()
                    .filter(|c| !c.is_control())
                    .collect();
                let trimmed = cleaned.trim_matches([' ', '\t']);
                let final_ver: String = trimmed.chars().take(MAX_VERSION_CHARS).collect();
                if !final_ver.is_empty() {
                    return Some(final_ver);
                }
            }
        }
    }
    None
}

pub fn load_approvals(paths: &Paths) -> Result<RecipeApprovals> {
    let path = paths.recipes_approved_file();
    let bytes = match read_file_safely(&path) {
        Ok(Some(data)) => data,
        Ok(None) => return Ok(RecipeApprovals::default()),
        Err(reason) => {
            return Err(AiupError::Catalog(format!(
                "Recipe approvals not used: {reason} ({}).",
                path.display()
            )));
        }
    };
    parse_approvals_bytes(&bytes, &path)
}

pub fn save_approvals(paths: &Paths, approvals: &RecipeApprovals) -> Result<()> {
    let path = paths.recipes_approved_file();
    if let Some(parent) = path.parent() {
        Paths::ensure_private_dir(parent)?;
    }
    check_existing_path_safety(&path).map_err(|reason| {
        AiupError::Catalog(format!(
            "Recipe approvals not written: {reason} ({}).",
            path.display()
        ))
    })?;

    let mut clean = BTreeMap::new();
    for (id, digest) in &approvals.approved {
        if valid_recipe_id(id) && is_valid_sha256(digest) {
            clean.insert(id.clone(), digest.clone());
        }
    }
    let payload = RecipeApprovals {
        schema: APPROVALS_SCHEMA.to_string(),
        approved: clean,
    };
    let mut text = serde_json::to_string_pretty(&payload)?;
    text.push('\n');
    if text.len() > MAX_FILE_BYTES {
        return Err(AiupError::Catalog(format!(
            "Recipe approvals not written: it would be larger than 64 KiB ({}).",
            path.display()
        )));
    }
    Paths::write_private_atomic(&path, text.as_bytes())?;
    Ok(())
}

pub fn approve_recipe(paths: &Paths, id: &str, digest: &str) -> Result<RecipeApprovals> {
    if !valid_recipe_id(id) {
        return Err(AiupError::Usage(format!("Not a valid recipe ID: {id}")));
    }
    if !is_valid_sha256(digest) {
        return Err(AiupError::Catalog(format!(
            "Invalid recipe digest for '{id}'"
        )));
    }
    let mut approvals = load_approvals(paths)?;
    approvals.approved.insert(id.to_string(), digest.to_string());
    save_approvals(paths, &approvals)?;
    Ok(approvals)
}

pub fn render_template(id: &str, platform: PlatformKind) -> String {
    let is_windows = matches!(platform, PlatformKind::Windows);
    let program = if is_windows {
        "C:\\Program Files\\Example\\example.exe"
    } else {
        "/usr/local/bin/example"
    };
    let quoted = if is_windows {
        format!("\"{program}\"")
    } else {
        program.to_string()
    };
    let os_name = platform_os_key(platform);

    let mut lines = vec![
        String::new(),
        format!("[{id}]"),
        format!("label    {id}"),
        format!("os       {os_name}"),
        format!(
            "# Remove the # in front of each line you need, then run: aiup recipe approve {id}"
        ),
        format!("# present  {program}"),
        format!("# version  {quoted} --version"),
        "# match    ([0-9][0-9.]*)".to_string(),
        format!("# latest   {quoted} --latest-version"),
        "# latest-match ([0-9][0-9.]*)".to_string(),
        format!("# update   {quoted} --update"),
    ];
    if !is_windows {
        lines.push("# sudo     no".to_string());
    }
    lines.push("# timeout  900".to_string());

    let mut out = lines.join("\n");
    out.push('\n');
    out
}

pub fn add_recipe_template(
    paths: &Paths,
    id: &str,
    platform: PlatformKind,
) -> Result<PathBuf> {
    if !valid_recipe_id(id) {
        return Err(AiupError::Usage(
            "Not a valid recipe ID: use 1 to 40 lowercase letters, digits and dashes, \
             starting with a letter or digit."
                .to_string(),
        ));
    }

    let path = paths.recipes_file();
    let existing_text = match read_file_safely(&path) {
        Ok(Some(bytes)) => String::from_utf8(bytes).map_err(|_| {
            AiupError::Catalog(format!(
                "Recipe file not used: it is not UTF-8 text ({}).",
                path.display()
            ))
        })?,
        Ok(None) => String::new(),
        Err(reason) => {
            return Err(AiupError::Catalog(format!(
                "Recipe file not used: {reason} ({}).",
                path.display()
            )));
        }
    };

    let empty_approvals = RecipeApprovals::default();
    let existing_entries = parse_recipes(&existing_text, platform, &empty_approvals, true)
        .map_err(|err| match err {
            AiupError::Catalog(reason) => AiupError::Catalog(format!(
                "Recipe file not used: {reason} ({}).",
                path.display()
            )),
            other => other,
        })?;

    if existing_entries.iter().any(|entry| entry.id == id) {
        return Err(AiupError::Usage(format!(
            "A recipe named {id} is already in {}.",
            path.display()
        )));
    }
    if existing_entries.len() >= MAX_RECIPES {
        return Err(AiupError::Catalog(format!(
            "The recipe file already holds {MAX_RECIPES} recipes: {}",
            path.display()
        )));
    }

    let has_text = !existing_text
        .strip_prefix('\u{feff}')
        .unwrap_or(&existing_text)
        .is_empty();
    let mut new_text = existing_text;
    if has_text && !new_text.ends_with('\n') {
        new_text.push('\n');
    }
    let block = render_template(id, platform);
    if has_text {
        new_text.push_str(&block);
    } else {
        new_text.push_str(block.trim_start_matches('\n'));
    }

    if new_text.len() > MAX_FILE_BYTES {
        return Err(AiupError::Catalog(format!(
            "The recipe file would be larger than 64 KiB: {}",
            path.display()
        )));
    }

    if let Some(parent) = path.parent() {
        Paths::ensure_private_dir(parent)?;
    }
    Paths::write_private_atomic(&path, new_text.as_bytes())?;
    Ok(path.to_path_buf())
}

fn parse_approvals_bytes(bytes: &[u8], path: &Path) -> Result<RecipeApprovals> {
    let text = std::str::from_utf8(bytes).map_err(|_| {
        AiupError::Catalog(format!(
            "Recipe approvals not used: it is not a valid approvals file ({}).",
            path.display()
        ))
    })?;
    let val: serde_json::Value = serde_json::from_str(text).map_err(|_| {
        AiupError::Catalog(format!(
            "Recipe approvals not used: it is not a valid approvals file ({}).",
            path.display()
        ))
    })?;
    let obj = val.as_object().ok_or_else(|| {
        AiupError::Catalog(format!(
            "Recipe approvals not used: it is not a valid approvals file ({}).",
            path.display()
        ))
    })?;
    if obj.get("schema").and_then(serde_json::Value::as_str) != Some(APPROVALS_SCHEMA) {
        return Err(AiupError::Catalog(format!(
            "Recipe approvals not used: it is not a valid approvals file ({}).",
            path.display()
        )));
    }
    let approved_obj = obj
        .get("approved")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| {
            AiupError::Catalog(format!(
                "Recipe approvals not used: it is not a valid approvals file ({}).",
                path.display()
            ))
        })?;

    let mut approved = BTreeMap::new();
    for (k, v) in approved_obj {
        if let Some(digest) = v.as_str() {
            if valid_recipe_id(k) && is_valid_sha256(digest) {
                approved.insert(k.clone(), digest.to_string());
            }
        }
    }
    Ok(RecipeApprovals {
        schema: APPROVALS_SCHEMA.to_string(),
        approved,
    })
}

fn compute_status(
    recipe_id: &str,
    digest: &str,
    approvals: &RecipeApprovals,
    enabled: bool,
) -> RecipeStatus {
    if !enabled {
        return RecipeStatus::Off;
    }
    match approvals.approved.get(recipe_id) {
        Some(known) if known == digest => RecipeStatus::Approved,
        Some(_) => RecipeStatus::Changed,
        None => RecipeStatus::New,
    }
}

fn refused_entry(
    id: &str,
    raw_block: String,
    digest: String,
    line: usize,
    reason: &str,
) -> RecipeEntry {
    RecipeEntry {
        id: id.to_string(),
        recipe: None,
        raw_block,
        digest,
        status: RecipeStatus::Error(format!("line {line}: {reason}")),
    }
}

fn trim_trailing_ws(line: &str) -> &str {
    line.trim_end_matches([' ', '\t'])
}

fn is_skipped_line(line: &str) -> bool {
    let rest = line.trim_start_matches([' ', '\t']);
    rest.is_empty() || rest.starts_with('#')
}

fn split_key_value(trimmed: &str) -> (&str, &str) {
    if let Some(pos) = trimmed.find([' ', '\t']) {
        let key = &trimmed[..pos];
        let rest = trimmed[pos..].trim_start_matches([' ', '\t']);
        (key, rest)
    } else {
        (trimmed, "")
    }
}

fn parse_os_list(value: &str) -> std::result::Result<Vec<String>, String> {
    let mut names = Vec::new();
    for part in value.split(',') {
        let name = part.trim_matches([' ', '\t']);
        if !VALID_OS_NAMES.contains(&name) {
            return Err("os must list linux, windows or macos, separated by commas".to_string());
        }
        names.push(name.to_string());
    }
    Ok(names)
}

fn is_absolute_path(path: &str, platform: PlatformKind) -> bool {
    if matches!(platform, PlatformKind::Windows) {
        let b = path.as_bytes();
        let has_drive = b.len() >= 3
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && (b[2] == b'\\' || b[2] == b'/');
        has_drive || path.starts_with("\\\\")
    } else {
        path.starts_with('/')
    }
}

fn base_name(path: &str, platform: PlatformKind) -> String {
    let raw = if matches!(platform, PlatformKind::Windows) {
        path.rsplit(['\\', '/']).next().unwrap_or(path)
    } else {
        path.rsplit('/').next().unwrap_or(path)
    };
    let mut name = raw.to_ascii_lowercase();
    if matches!(platform, PlatformKind::Windows) {
        while name.ends_with('.') || name.ends_with(' ') {
            name.pop();
        }
    }
    for suffix in WRAPPER_SUFFIXES {
        if let Some(stripped) = name.strip_suffix(suffix) {
            return stripped.to_string();
        }
    }
    name
}

fn has_control_char(s: &str) -> bool {
    s.chars().any(char::is_control)
}

fn shown_snippet(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .take(60)
        .collect()
}

fn is_valid_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn bracket_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start + 1;
    if i < bytes.len() && bytes[i] == b'^' {
        i += 1;
    }
    if i < bytes.len() && bytes[i] == b']' {
        i += 1;
    }
    while i < bytes.len() {
        match bytes[i] {
            b']' => return Some(i),
            b'\\' | b'[' => return None,
            _ => i += 1,
        }
    }
    None
}

fn bracket_ranges_ok(raw: &str) -> bool {
    let body = raw.strip_prefix('^').unwrap_or(raw);
    if body.is_empty() {
        return false;
    }
    if body.contains("&&") || body.contains("~~") || body.contains("||") || body.contains("--") {
        return false;
    }
    let bytes = body.as_bytes();
    let last = bytes.len() - 1;
    let mut i = 0usize;
    while i <= last {
        if bytes[i] == b'-' && i != 0 && i != last {
            return false;
        }
        if i + 2 <= last && bytes[i + 1] == b'-' {
            i += 3;
        } else {
            i += 1;
        }
    }
    true
}

fn parse_repeat_brace(bytes: &[u8], start: usize) -> Option<(u32, u32, usize)> {
    let mut i = start + 1;
    let m_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() && (i - m_start) < 3 {
        i += 1;
    }
    if i == m_start || i >= bytes.len() {
        return None;
    }
    let low_str = std::str::from_utf8(&bytes[m_start..i]).ok()?;
    let low: u32 = low_str.parse().ok()?;

    if bytes[i] == b'}' {
        return Some((low, low, i + 1));
    }
    if bytes[i] != b',' {
        return None;
    }
    i += 1;
    if i >= bytes.len() {
        return None;
    }
    if bytes[i] == b'}' {
        return Some((low, low, i + 1));
    }
    let n_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() && (i - n_start) < 3 {
        i += 1;
    }
    if i == n_start || i >= bytes.len() || bytes[i] != b'}' {
        return None;
    }
    let high_str = std::str::from_utf8(&bytes[n_start..i]).ok()?;
    let high: u32 = high_str.parse().ok()?;
    Some((low, high, i + 1))
}

fn is_unicode_format_char(c: char) -> bool {
    let cp = c as u32;
    matches!(
        cp,
        0x00AD
            | 0x0600..=0x0605
            | 0x061C
            | 0x06DD
            | 0x070F
            | 0x0890..=0x0891
            | 0x08E2
            | 0x180E
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x2064
            | 0x2066..=0x206F
            | 0xFEFF
            | 0xFFF9..=0xFFFB
            | 0x110BD
            | 0x110CD
            | 0x13430..=0x1343F
            | 0x1BCA0..=0x1BCA3
            | 0x1D173..=0x1D17A
            | 0xE0001
            | 0xE0020..=0xE007F
    )
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn read_file_safely(path: &Path) -> std::result::Result<Option<Vec<u8>>, String> {
    if let Some(parent) = path.parent() {
        match fs::symlink_metadata(parent) {
            Ok(meta) => check_dir_meta(&meta)?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(format!("its folder could not be checked: {err}")),
        }
    }

    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("it could not be read: {err}")),
    };
    let meta = file
        .metadata()
        .map_err(|err| format!("it could not be checked: {err}"))?;
    check_file_meta(path, &meta)?;

    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("it could not be read: {err}"))?;
    if bytes.len() > MAX_FILE_BYTES {
        return Err("it is larger than 64 KiB".to_string());
    }
    Ok(Some(bytes))
}

fn check_existing_path_safety(path: &Path) -> std::result::Result<(), String> {
    if let Some(parent) = path.parent() {
        match fs::symlink_metadata(parent) {
            Ok(meta) => check_dir_meta(&meta)?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(format!("its folder could not be checked: {err}")),
        }
    }
    match fs::symlink_metadata(path) {
        Ok(meta) => check_file_meta(path, &meta),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            check_windows_profile_containment(path)
        }
        Err(err) => Err(format!("it could not be checked: {err}")),
    }
}

fn check_dir_meta(meta: &fs::Metadata) -> std::result::Result<(), String> {
    if meta.file_type().is_symlink() {
        return Err("its folder is a symbolic link".to_string());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err("its folder is a reparse point".to_string());
        }
    }
    if !meta.file_type().is_dir() {
        return Err("its folder is not a directory".to_string());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (meta.mode() & 0o022) != 0 {
            return Err("other users can change its folder; fix it with chmod go-w".to_string());
        }
    }
    Ok(())
}

fn check_file_meta(path: &Path, meta: &fs::Metadata) -> std::result::Result<(), String> {
    if meta.file_type().is_symlink() {
        return Err("it is a symbolic link".to_string());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err("it is a symbolic link".to_string());
        }
    }
    if !meta.file_type().is_file() {
        return Err("it is not a regular file".to_string());
    }
    if meta.len() > MAX_FILE_BYTES as u64 {
        return Err("it is larger than 64 KiB".to_string());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (meta.mode() & 0o022) != 0 {
            return Err("other users can change it; fix it with chmod go-w".to_string());
        }
        let _ = path;
    }
    #[cfg(windows)]
    {
        check_windows_profile_containment(path)?;
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
    }
    Ok(())
}

#[cfg(windows)]
fn check_windows_profile_containment(path: &Path) -> std::result::Result<(), String> {
    if let Some(profile) = std::env::var_os("USERPROFILE") {
        let profile_path = fs::canonicalize(PathBuf::from(profile))
            .map_err(|_| "it is outside your user profile folder".to_string())?;
        let candidate = if path.exists() {
            fs::canonicalize(path)
        } else if let Some(parent) = path.parent() {
            fs::canonicalize(parent)
        } else {
            return Err("it is outside your user profile folder".to_string());
        }
        .map_err(|_| "it is outside your user profile folder".to_string())?;
        let prof_parts: Vec<String> = profile_path
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
            .collect();
        let cand_parts: Vec<String> = candidate
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
            .collect();
        if cand_parts.len() < prof_parts.len() || cand_parts[..prof_parts.len()] != prof_parts[..] {
            return Err("it is outside your user profile folder".to_string());
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn check_windows_profile_containment(_path: &Path) -> std::result::Result<(), String> {
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &b in digest.iter() {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}
