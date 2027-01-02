use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::CATALOG_MANIFEST_SHA256;
use crate::catalog::loader::{Catalog, default_channel_for, is_pseudo_category};
use crate::error::{AiupError, Result};
use crate::model::{CatalogEntry, PlatformKind, PlatformTarget};
use crate::timeutil::today_utc_ymd;

struct HomebrewCategoryMeta {
    id: &'static str,
    name: &'static str,
    emoji: &'static str,
    blurb: &'static str,
}

const HOMEBREW_EXPORT_CATEGORIES: &[HomebrewCategoryMeta] = &[
    HomebrewCategoryMeta {
        id: "homebrew",
        name: "Other packages",
        emoji: "🍺",
        blurb: "Homebrew extras outside the managed catalog, plus a short recommended list",
    },
    HomebrewCategoryMeta {
        id: "homebrew/casks",
        name: "Apps",
        emoji: "📦",
        blurb: "GUI apps Homebrew already installed on your Mac",
    },
    HomebrewCategoryMeta {
        id: "homebrew/fonts",
        name: "Fonts",
        emoji: "🔤",
        blurb: "Font casks from Homebrew",
    },
    HomebrewCategoryMeta {
        id: "homebrew/formulae",
        name: "Commands",
        emoji: "🛠️",
        blurb: "CLI formulae Homebrew already installed on your Mac",
    },
    HomebrewCategoryMeta {
        id: "homebrew/libraries",
        name: "Support libraries",
        emoji: "📚",
        blurb: "Libraries Homebrew already installed on your Mac",
    },
    HomebrewCategoryMeta {
        id: "homebrew/recommended",
        name: "Suggestions",
        emoji: "⭐",
        blurb: "Optional packages listed below. These suggestions are separate from the managed tools.",
    },
    HomebrewCategoryMeta {
        id: "homebrew/available",
        name: "More packages",
        emoji: "🗂️",
        blurb: "Formulae and non-font casks available from your installed Homebrew taps",
    },
];

#[derive(Clone, Copy, Serialize)]
struct ExportRecommended {
    kind: &'static str,
    id: &'static str,
    label: &'static str,
}

const HOMEBREW_RECOMMENDED: &[ExportRecommended] = &[
    ExportRecommended { kind: "cask", id: "raycast", label: "Raycast launcher" },
    ExportRecommended { kind: "cask", id: "obsidian", label: "Obsidian notes" },
    ExportRecommended { kind: "cask", id: "docker", label: "Docker Desktop" },
    ExportRecommended { kind: "cask", id: "linear", label: "Linear issue tracker" },
    ExportRecommended { kind: "cask", id: "notion", label: "Notion" },
    ExportRecommended { kind: "cask", id: "copilot-cli", label: "GitHub Copilot CLI (Homebrew cask)" },
    ExportRecommended { kind: "cask", id: "cursor-cli", label: "Cursor Agent CLI cask" },
    ExportRecommended { kind: "cask", id: "claude-code", label: "Claude Code cask" },
    ExportRecommended { kind: "cask", id: "warp-agent-cli", label: "Warp Agent CLI cask" },
    ExportRecommended { kind: "cask", id: "coderabbit", label: "CodeRabbit AI review" },
    ExportRecommended { kind: "cask", id: "auto-claude", label: "Auto Claude" },
    ExportRecommended { kind: "cask", id: "monet", label: "Monet: mission control for coding agents" },
    ExportRecommended { kind: "cask", id: "ollamac", label: "Ollamac local chat" },
    ExportRecommended { kind: "cask", id: "notesollama", label: "NotesOllama" },
    ExportRecommended { kind: "cask", id: "tableplus", label: "TablePlus database GUI" },
    ExportRecommended { kind: "cask", id: "postman", label: "Postman API client" },
    ExportRecommended { kind: "cask", id: "insomnia", label: "Insomnia API client" },
    ExportRecommended { kind: "cask", id: "1password", label: "1Password" },
    ExportRecommended { kind: "cask", id: "secretive", label: "Secretive SSH keys" },
    ExportRecommended { kind: "cask", id: "stats", label: "Stats menu-bar monitors" },
    ExportRecommended { kind: "cask", id: "iina", label: "IINA media player" },
    ExportRecommended { kind: "cask", id: "neovide", label: "Neovide (Neovim GUI)" },
    ExportRecommended { kind: "cask", id: "fork", label: "Fork git client" },
    ExportRecommended { kind: "cask", id: "sublime-merge", label: "Sublime Merge" },
    ExportRecommended { kind: "cask", id: "figma", label: "Figma" },
    ExportRecommended { kind: "cask", id: "brave-browser", label: "Brave Browser" },
    ExportRecommended { kind: "cask", id: "firefox", label: "Firefox" },
    ExportRecommended { kind: "cask", id: "utm", label: "UTM virtual machines" },
    ExportRecommended { kind: "formula", id: "jq", label: "jq JSON processor" },
    ExportRecommended { kind: "formula", id: "neovim", label: "Neovim" },
    ExportRecommended { kind: "formula", id: "go", label: "Go language" },
    ExportRecommended { kind: "formula", id: "cmake", label: "CMake" },
    ExportRecommended { kind: "formula", id: "ninja", label: "Ninja build" },
    ExportRecommended { kind: "formula", id: "tree", label: "tree directory listing" },
    ExportRecommended { kind: "formula", id: "watch", label: "watch repeating command" },
    ExportRecommended { kind: "formula", id: "wget", label: "wget" },
    ExportRecommended { kind: "formula", id: "curl", label: "curl" },
    ExportRecommended { kind: "formula", id: "ripgrep", label: "ripgrep (rg)" },
    ExportRecommended { kind: "formula", id: "fd", label: "fd file finder" },
    ExportRecommended { kind: "formula", id: "starship", label: "Starship prompt" },
    ExportRecommended { kind: "formula", id: "eza", label: "eza (ls)" },
    ExportRecommended { kind: "formula", id: "bat", label: "bat (cat)" },
    ExportRecommended { kind: "formula", id: "git-delta", label: "delta git pager" },
    ExportRecommended { kind: "formula", id: "gh", label: "Homebrew formula gh" },
    ExportRecommended { kind: "formula", id: "git", label: "git" },
    ExportRecommended { kind: "formula", id: "lazygit", label: "lazygit" },
    ExportRecommended { kind: "formula", id: "helix", label: "Helix editor" },
    ExportRecommended { kind: "formula", id: "direnv", label: "direnv" },
    ExportRecommended { kind: "formula", id: "just", label: "just command runner" },
    ExportRecommended { kind: "formula", id: "yarn", label: "yarn" },
    ExportRecommended { kind: "formula", id: "podman", label: "Podman" },
    ExportRecommended { kind: "formula", id: "kubectl", label: "kubectl" },
    ExportRecommended { kind: "formula", id: "helm", label: "Helm" },
    ExportRecommended { kind: "formula", id: "terraform", label: "Terraform" },
];

#[derive(Debug, Clone)]
pub struct SyncReport {
    pub version: String,
    pub tool_count: usize,
    pub linux_count: usize,
    pub windows_count: usize,
    pub manifest_sha256: String,
    pub export_sha256: String,
    pub updated_files: Vec<PathBuf>,
}

#[derive(Serialize)]
struct ExportDoc<'a> {
    name: &'static str,
    version: &'a str,
    categories: Vec<ExportCategory<'a>>,
    tools: Vec<ExportTool<'a>>,
    recommended: Vec<ExportRecommended>,
    #[serde(rename = "platformCounts", skip_serializing_if = "Option::is_none")]
    platform_counts: Option<PlatformCounts>,
}

#[derive(Serialize)]
struct PlatformCounts {
    linux: usize,
    windows: usize,
}

#[derive(Serialize)]
struct ExportCategory<'a> {
    id: &'a str,
    name: &'a str,
    emoji: &'a str,
    blurb: &'a str,
    tools: Vec<ExportTool<'a>>,
}

#[derive(Serialize)]
struct ExportTool<'a> {
    id: &'a str,
    category: &'a str,
    kind: &'a str,
    lifecycle: &'a str,
    docs: &'a str,
    label: &'a str,
    platforms: ExportPlatforms<'a>,
}

#[derive(Serialize)]
struct ExportPlatforms<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    macos: Option<ExportMacos<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    linux: Option<Vec<ExportTarget<'a>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    windows: Option<Vec<ExportTarget<'a>>>,
}

#[derive(Serialize)]
struct ExportMacos<'a> {
    kind: &'a str,
    target: &'a str,
}

#[derive(Serialize)]
struct ExportTarget<'a> {
    channel: &'a str,
    package: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    flags: Option<Vec<&'a str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    install_script: Option<&'a str>,
}

pub fn export_json(catalog: &Catalog, platform_filter: Option<PlatformKind>) -> Result<String> {
    let doc = build_export_doc(catalog, platform_filter, false);
    let mut out = serde_json::to_string_pretty(&doc)?;
    out.push('\n');
    Ok(out)
}

pub fn export_markdown(catalog: &Catalog, platform_filter: Option<PlatformKind>) -> String {
    let linux_count = catalog
        .entries
        .iter()
        .filter(|e| !e.linux_targets.is_empty())
        .count();
    let windows_count = catalog
        .entries
        .iter()
        .filter(|e| !e.windows_targets.is_empty())
        .count();
    let total = catalog.entries.len();

    let mut out = String::new();
    let _ = writeln!(out, "# Catalog ({})", catalog.version);
    out.push('\n');
    out.push_str("Generated from `aiup catalog --markdown`.\n\n");

    if platform_filter.is_none() {
        let _ = writeln!(
            out,
            "{linux_count} of {total} tools have a Linux install target and {windows_count} have a Windows one. \
             The Linux and Windows columns name the channel aiup prefers there. \
             A blank cell means the catalog has no install target for that system."
        );
        out.push('\n');
    }

    for cat in catalog.tool_categories() {
        if cat.emoji.is_empty() {
            let _ = writeln!(out, "## {} (`{}`)", cat.name, cat.id);
        } else {
            let _ = writeln!(out, "## {} {} (`{}`)", cat.emoji, cat.name, cat.id);
        }
        out.push('\n');
        if !cat.blurb.is_empty() {
            out.push_str(&cat.blurb);
            out.push_str("\n\n");
        }

        match platform_filter {
            None => {
                out.push_str("| Id | Label | Linux | Windows |\n");
                out.push_str("|---|---|---|---|\n");
                for entry in catalog.tools_in_category(&cat.id) {
                    let linux_ch = default_channel_for(entry, PlatformKind::Linux);
                    let win_ch = default_channel_for(entry, PlatformKind::Windows);
                    let _ = writeln!(
                        out,
                        "| `{}` | {} | {} | {} |",
                        entry.id,
                        md_cell(&entry.label),
                        linux_ch,
                        win_ch
                    );
                }
            }
            Some(PlatformKind::Linux) => {
                out.push_str("| Id | Label | Linux |\n");
                out.push_str("|---|---|---|\n");
                for entry in catalog.tools_in_category(&cat.id) {
                    let linux_ch = default_channel_for(entry, PlatformKind::Linux);
                    let _ = writeln!(
                        out,
                        "| `{}` | {} | {} |",
                        entry.id,
                        md_cell(&entry.label),
                        linux_ch
                    );
                }
            }
            Some(PlatformKind::Windows) => {
                out.push_str("| Id | Label | Windows |\n");
                out.push_str("|---|---|---|\n");
                for entry in catalog.tools_in_category(&cat.id) {
                    let win_ch = default_channel_for(entry, PlatformKind::Windows);
                    let _ = writeln!(
                        out,
                        "| `{}` | {} | {} |",
                        entry.id,
                        md_cell(&entry.label),
                        win_ch
                    );
                }
            }
            Some(_) => {
                out.push_str("| Id | Label | macOS |\n");
                out.push_str("|---|---|---|\n");
                for entry in catalog.tools_in_category(&cat.id) {
                    let _ = writeln!(
                        out,
                        "| `{}` | {} | {} |",
                        entry.id,
                        md_cell(&entry.label),
                        entry.kind
                    );
                }
            }
        }
        out.push('\n');
    }

    if !matches!(
        platform_filter,
        Some(PlatformKind::Linux | PlatformKind::Windows)
    ) {
        let root = &HOMEBREW_EXPORT_CATEGORIES[0];
        let _ = writeln!(out, "## {} {} (`{}`)", root.emoji, root.name, root.id);
        out.push('\n');
        out.push_str(root.blurb);
        out.push_str("\n\n");
        out.push_str("| Child | What |\n");
        out.push_str("|---|---|\n");
        for child in &HOMEBREW_EXPORT_CATEGORIES[1..] {
            let short = child.id.strip_prefix("homebrew/").unwrap_or(child.id);
            let _ = writeln!(out, "| `{short}` | {} |", md_cell(child.blurb));
        }
        out.push_str("\nRecommended extras:\n\n");
        out.push_str("| Type | Id | Label |\n");
        out.push_str("|---|---|---|\n");
        for rec in HOMEBREW_RECOMMENDED {
            let _ = writeln!(
                out,
                "| {} | `{}` | {} |",
                rec.kind,
                rec.id,
                md_cell(rec.label)
            );
        }
        out.push('\n');
    }

    out
}

pub fn export_contracts_tsv(catalog: &Catalog) -> String {
    let mut out = String::new();
    out.push_str("id\tkind\ttarget\tdependencies\tversion\tinstall\tupdate\tremove\n");

    for entry in &catalog.entries {
        let (target, version, install, update, remove) = match entry.kind.as_str() {
            "aiup-npm" => (
                entry.macos_package.clone(),
                "npm-package-json",
                "npm-prefix",
                "npm-prefix",
                "npm-prefix",
            ),
            "brew-formula" => (
                entry.macos_package.clone(),
                "brew-formula-record",
                "brew-formula",
                "brew-formula",
                "brew-formula",
            ),
            "brew-cask" => (
                entry.macos_package.clone(),
                "brew-cask-or-app",
                "brew-cask",
                "brew-cask",
                "brew-cask",
            ),
            "curl-installer" => {
                let url = entry
                    .linux_targets
                    .iter()
                    .find(|t| t.channel == "script")
                    .map(|t| t.spec.clone())
                    .unwrap_or_else(|| entry.docs.clone());
                (
                    url,
                    "cli-version",
                    "official-installer",
                    "official-installer",
                    "bounded-user-path",
                )
            }
            "uv-tool" => (
                entry.macos_package.clone(),
                "uv-package-or-cli",
                "uv-tool",
                "uv-tool",
                "uv-tool",
            ),
            "app" => {
                let app_path = if entry.id == "screenpipe" {
                    "/Applications/screenpipe.app".to_string()
                } else if !entry.macos_package.is_empty() {
                    entry.macos_package.clone()
                } else {
                    format!("/Applications/{}.app", entry.id)
                };
                (
                    app_path,
                    "app-bundle",
                    "dedicated-verified-app",
                    "dedicated-verified-app",
                    "exact-app-bundle",
                )
            }
            "special" => {
                let bin = entry
                    .commands
                    .first()
                    .cloned()
                    .unwrap_or_else(|| entry.id.clone());
                (
                    bin,
                    "dedicated-or-cli",
                    "dedicated",
                    "dedicated",
                    "dedicated",
                )
            }
            _ => (String::new(), "", "", "", ""),
        };

        let deps = contract_dependencies(entry);
        let _ = writeln!(
            out,
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            entry.id, entry.kind, target, deps, version, install, update, remove
        );
    }

    out
}

pub fn sync_public_docs(catalog: &Catalog, repo_root: &Path) -> Result<SyncReport> {
    let site_catalog_path = repo_root.join("site").join("catalog.json");
    let docs_catalog_path = repo_root.join("docs").join("catalog.md");
    let showcase_path = repo_root.join("showcase.json");

    for path in [&site_catalog_path, &docs_catalog_path, &showcase_path] {
        preflight_regular_output(path)?;
    }

    let manifest_path = repo_root
        .join("macos")
        .join("catalog")
        .join("manifest.tsv");
    let manifest_sha256 = if manifest_path.is_file() {
        sha256_hex(&fs::read(&manifest_path)?)
    } else {
        CATALOG_MANIFEST_SHA256.to_string()
    };

    let canonical_export = export_json(catalog, None)?;
    let export_sha256 = sha256_hex(canonical_export.as_bytes());

    let site_doc = build_export_doc(catalog, None, true);
    let mut site_catalog_json = serde_json::to_string_pretty(&site_doc)?;
    site_catalog_json.push('\n');

    let docs_catalog_md = export_markdown(catalog, None);

    let today = today_utc_ymd();
    let showcase_raw = fs::read_to_string(&showcase_path)?;
    let mut showcase: Value = serde_json::from_str(&showcase_raw)?;
    update_showcase_tools_metric(
        &mut showcase,
        catalog,
        &today,
        &manifest_sha256,
        &export_sha256,
    )?;
    let mut showcase_json = serde_json::to_string_pretty(&showcase)?;
    showcase_json.push('\n');

    let planned: Vec<(PathBuf, Vec<u8>)> = vec![
        (site_catalog_path, site_catalog_json.into_bytes()),
        (docs_catalog_path, docs_catalog_md.into_bytes()),
        (showcase_path, showcase_json.into_bytes()),
    ];

    let mut to_write = Vec::new();
    for (path, content) in planned {
        let unchanged = fs::read(&path)
            .map(|existing| existing == content)
            .unwrap_or(false);
        if !unchanged {
            to_write.push((path, content));
        }
    }

    let mut staged: Vec<(PathBuf, PathBuf)> = Vec::new();
    let write_result: Result<()> = (|| {
        for (idx, (dest, content)) in to_write.iter().enumerate() {
            let tmp = stage_temp_file(dest, content, idx)?;
            staged.push((tmp, dest.clone()));
        }
        for (tmp, dest) in &staged {
            crate::paths::rename_atomic(tmp, dest)?;
        }
        Ok(())
    })();

    if let Err(err) = write_result {
        for (tmp, _) in staged {
            let _ = fs::remove_file(tmp);
        }
        return Err(err);
    }

    let linux_count = catalog
        .entries
        .iter()
        .filter(|e| !e.linux_targets.is_empty())
        .count();
    let windows_count = catalog
        .entries
        .iter()
        .filter(|e| !e.windows_targets.is_empty())
        .count();

    Ok(SyncReport {
        version: catalog.version.clone(),
        tool_count: catalog.entries.len(),
        linux_count,
        windows_count,
        manifest_sha256,
        export_sha256,
        updated_files: to_write.into_iter().map(|(p, _)| p).collect(),
    })
}

fn build_export_doc<'a>(
    catalog: &'a Catalog,
    platform_filter: Option<PlatformKind>,
    include_counts: bool,
) -> ExportDoc<'a> {
    let tools: Vec<ExportTool<'a>> = catalog
        .entries
        .iter()
        .map(|entry| build_export_tool(entry, platform_filter))
        .collect();

    let include_macos = !matches!(
        platform_filter,
        Some(PlatformKind::Linux | PlatformKind::Windows)
    );
    let mut categories = Vec::new();
    for cat in &catalog.categories {
        if is_pseudo_category(&cat.id) {
            continue;
        }
        let members: Vec<ExportTool<'a>> = catalog
            .entries
            .iter()
            .filter(|e| e.category == cat.id)
            .map(|e| build_export_tool(e, platform_filter))
            .collect();
        categories.push(ExportCategory {
            id: &cat.id,
            name: &cat.name,
            emoji: &cat.emoji,
            blurb: &cat.blurb,
            tools: members,
        });
    }
    if include_macos {
        for cat in HOMEBREW_EXPORT_CATEGORIES {
            categories.push(ExportCategory {
                id: cat.id,
                name: cat.name,
                emoji: cat.emoji,
                blurb: cat.blurb,
                tools: Vec::new(),
            });
        }
    }

    let platform_counts = if include_counts {
        Some(PlatformCounts {
            linux: catalog
                .entries
                .iter()
                .filter(|e| !e.linux_targets.is_empty())
                .count(),
            windows: catalog
                .entries
                .iter()
                .filter(|e| !e.windows_targets.is_empty())
                .count(),
        })
    } else {
        None
    };

    ExportDoc {
        name: "aiup",
        version: &catalog.version,
        categories,
        tools,
        recommended: if include_macos {
            HOMEBREW_RECOMMENDED.to_vec()
        } else {
            Vec::new()
        },
        platform_counts,
    }
}

fn build_export_tool<'a>(
    entry: &'a CatalogEntry,
    platform_filter: Option<PlatformKind>,
) -> ExportTool<'a> {
    let include_macos = match platform_filter {
        None => true,
        Some(PlatformKind::Linux | PlatformKind::Windows) => false,
        Some(_) => true,
    };
    let include_linux = match platform_filter {
        None | Some(PlatformKind::Linux) => true,
        _ => false,
    };
    let include_windows = match platform_filter {
        None | Some(PlatformKind::Windows) => true,
        _ => false,
    };

    let macos = if include_macos {
        Some(ExportMacos {
            kind: &entry.kind,
            target: &entry.macos_package,
        })
    } else {
        None
    };
    let linux = if include_linux && !entry.linux_targets.is_empty() {
        Some(build_export_targets(&entry.linux_targets))
    } else {
        None
    };
    let windows = if include_windows && !entry.windows_targets.is_empty() {
        Some(build_export_targets(&entry.windows_targets))
    } else {
        None
    };

    ExportTool {
        id: &entry.id,
        category: &entry.category,
        kind: &entry.kind,
        lifecycle: &entry.lifecycle,
        docs: &entry.docs,
        label: &entry.label,
        platforms: ExportPlatforms {
            macos,
            linux,
            windows,
        },
    }
}

fn build_export_targets<'a>(targets: &'a [PlatformTarget]) -> Vec<ExportTarget<'a>> {
    // Fold a vendor + script pair in the same OS target list into one vendor JSON
    // object carrying install_script, matching runtime/aiup/catalog/targets.py.
    let vendor_pos = targets.iter().position(|t| t.channel == "vendor");
    let script_pos = targets.iter().position(|t| t.channel == "script");
    let merged_script = match (vendor_pos, script_pos) {
        (Some(_), Some(sp)) => Some((sp, targets[sp].spec.as_str())),
        _ => None,
    };

    let mut out = Vec::with_capacity(targets.len());
    for (idx, target) in targets.iter().enumerate() {
        if let Some((sp, _)) = merged_script {
            if idx == sp {
                continue;
            }
        }
        if target.channel == "vendor" {
            let install_script = merged_script.and_then(|(_, url)| {
                if url != target.spec {
                    Some(url)
                } else {
                    None
                }
            });
            out.push(ExportTarget {
                channel: "vendor",
                package: &target.spec,
                flags: None,
                install_script,
            });
        } else if target.channel == "snap" {
            if let Some((pkg, flag)) = target.spec.split_once(' ') {
                out.push(ExportTarget {
                    channel: "snap",
                    package: pkg,
                    flags: Some(vec![flag]),
                    install_script: None,
                });
            } else {
                out.push(ExportTarget {
                    channel: "snap",
                    package: &target.spec,
                    flags: None,
                    install_script: None,
                });
            }
        } else {
            out.push(ExportTarget {
                channel: &target.channel,
                package: &target.spec,
                flags: None,
                install_script: None,
            });
        }
    }
    out
}

fn contract_dependencies(entry: &CatalogEntry) -> &'static str {
    match entry.id.as_str() {
        "brew" | "uv" => return "",
        "npm" => return "brew",
        _ => {}
    }
    match entry.kind.as_str() {
        "aiup-npm" => "npm",
        "brew-formula" | "brew-cask" => "brew",
        "uv-tool" => "uv",
        "special" => match entry.id.as_str() {
            "pi" | "kilo" | "gemini" | "copilot" | "qwen" | "codex" => "npm",
            _ => "",
        },
        _ => "",
    }
}

fn md_cell(text: &str) -> String {
    text.replace('|', "\\|").replace('\n', " ")
}

fn update_showcase_tools_metric(
    showcase: &mut Value,
    catalog: &Catalog,
    today: &str,
    manifest_sha256: &str,
    export_sha256: &str,
) -> Result<()> {
    let root = showcase.as_object_mut().ok_or_else(|| {
        AiupError::Catalog("showcase.json: expected a top-level JSON object".to_string())
    })?;
    let metrics = root
        .get_mut("metrics")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| {
            AiupError::Catalog("showcase.json: metrics must be an array of objects".to_string())
        })?;

    // Check for duplicate metric keys and ambiguous reviewed labels before writing.
    let mut seen_keys = HashSet::new();
    for item in metrics.iter() {
        let obj = item.as_object().ok_or_else(|| {
            AiupError::Catalog("showcase.json: every metric must be an object".to_string())
        })?;
        if let Some(key_val) = obj.get("key") {
            let key = key_val.as_str().ok_or_else(|| {
                AiupError::Catalog("showcase.json: metric key must be a string".to_string())
            })?;
            if !seen_keys.insert(key.to_string()) {
                return Err(AiupError::Catalog(format!(
                    "showcase.json has duplicate metric key '{key}'; resolve ambiguous metrics first"
                )));
            }
        }
    }

    let mut metrics_changed = false;
    for (expected_label, expected_key) in [
        ("Catalog tools", "tools"),
        ("macOS", "platform"),
        ("Daemons", "background"),
    ] {
        let mut matched = Vec::new();
        for (idx, item) in metrics.iter().enumerate() {
            if let Some(obj) = item.as_object() {
                let key_matches = obj.get("key").and_then(Value::as_str) == Some(expected_key);
                let label_matches =
                    obj.get("label").and_then(Value::as_str) == Some(expected_label);
                if key_matches || label_matches {
                    matched.push(idx);
                }
            }
        }
        if matched.len() != 1 {
            return Err(AiupError::Catalog(format!(
                "showcase.json needs exactly one {expected_label} metric (key: {expected_key}); \
                 resolve ambiguous metrics first"
            )));
        }
        let obj = metrics[matched[0]].as_object_mut().unwrap();
        let label_ok = obj.get("label").and_then(Value::as_str) == Some(expected_label);
        let key_ok = match obj.get("key") {
            Some(v) => v.as_str() == Some(expected_key),
            None => true,
        };
        if !label_ok || !key_ok {
            return Err(AiupError::Catalog(format!(
                "showcase.json {expected_label} metric conflicts with key '{expected_key}'"
            )));
        }
        if expected_key != "tools" && !obj.contains_key("key") {
            obj.insert("key".to_string(), Value::String(expected_key.to_string()));
            metrics_changed = true;
        }
    }

    // Update ONLY the tools metric; preserve platform, background and all other metrics untouched.
    let tools_metric = metrics
        .iter_mut()
        .find(|m| {
            m.as_object()
                .map(|o| {
                    o.get("key").and_then(Value::as_str) == Some("tools")
                        || o.get("label").and_then(Value::as_str) == Some("Catalog tools")
                })
                .unwrap_or(false)
        })
        .and_then(Value::as_object_mut)
        .ok_or_else(|| {
            AiupError::Catalog("showcase.json is missing the Catalog tools metric".to_string())
        })?;

    let previous_as_of = tools_metric
        .get("asOf")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let mut before_without_as_of = tools_metric.clone();
    before_without_as_of.remove("asOf");

    tools_metric.insert(
        "value".to_string(),
        Value::String(catalog.entries.len().to_string()),
    );
    tools_metric.insert(
        "label".to_string(),
        Value::String("Catalog tools".to_string()),
    );
    tools_metric.insert("key".to_string(), Value::String("tools".to_string()));
    tools_metric.insert("round".to_string(), Value::String("exact".to_string()));

    let mut provenance = match tools_metric.get("provenance") {
        Some(Value::Object(map)) => map.clone(),
        Some(_) => {
            return Err(AiupError::Catalog(
                "showcase.json: tools metric provenance must be an object".to_string(),
            ));
        }
        None => Map::new(),
    };
    provenance.insert(
        "producer".to_string(),
        Value::String("aiup catalog --sync-docs".to_string()),
    );
    provenance.insert(
        "catalogCommand".to_string(),
        Value::String("aiup catalog --json --platform all".to_string()),
    );
    provenance.insert(
        "population".to_string(),
        Value::String("top-level tools: curated manifest entries".to_string()),
    );
    provenance.insert(
        "runtimeVersion".to_string(),
        Value::String(catalog.version.clone()),
    );
    provenance.insert(
        "manifestSha256".to_string(),
        Value::String(manifest_sha256.to_string()),
    );
    provenance.insert(
        "exportSha256".to_string(),
        Value::String(export_sha256.to_string()),
    );
    tools_metric.insert("provenance".to_string(), Value::Object(provenance));

    let mut after_without_as_of = tools_metric.clone();
    after_without_as_of.remove("asOf");
    if after_without_as_of != before_without_as_of || previous_as_of.is_none() {
        tools_metric.insert("asOf".to_string(), Value::String(today.to_string()));
        metrics_changed = true;
    }

    let has_updated = root
        .get("updated")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    if metrics_changed || !has_updated {
        root.insert("updated".to_string(), Value::String(today.to_string()));
    }
    Ok(())
}

fn preflight_regular_output(path: &Path) -> Result<()> {
    let parent = path.parent().ok_or_else(|| {
        AiupError::Catalog(format!("output path has no parent: {}", path.display()))
    })?;
    let parent_meta = fs::symlink_metadata(parent).map_err(|err| {
        AiupError::Catalog(format!(
            "missing output directory {}: {err}",
            parent.display()
        ))
    })?;
    if parent_meta.file_type().is_symlink() || !parent_meta.file_type().is_dir() {
        return Err(AiupError::Catalog(format!(
            "output directory is not a regular directory: {}",
            parent.display()
        )));
    }
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(AiupError::Catalog(format!(
                    "output is not a regular file: {}",
                    path.display()
                )));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    Ok(())
}

fn stage_temp_file(dest: &Path, content: &[u8], idx: usize) -> Result<PathBuf> {
    let parent = dest.parent().ok_or_else(|| {
        AiupError::Catalog(format!("output path has no parent: {}", dest.display()))
    })?;
    let name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("output");
    let pid = std::process::id();
    for attempt in 0u32..32 {
        let candidate = parent.join(format!(".{name}.sync-{pid}-{idx}-{attempt}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut file) => {
                if let Err(err) = file.write_all(content).and_then(|()| file.sync_all()) {
                    drop(file);
                    let _ = fs::remove_file(&candidate);
                    return Err(err.into());
                }
                return Ok(candidate);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err.into()),
        }
    }
    Err(AiupError::Other(format!(
        "could not allocate temporary file beside {}",
        dest.display()
    )))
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
