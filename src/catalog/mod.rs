pub mod export;
pub mod loader;
pub mod recipes;

pub use export::*;
pub use loader::Catalog;
pub use recipes::*;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use flate2::read::DeflateDecoder;
use serde::Deserialize;

use crate::AIUP_VERSION;
use crate::config::Config;
use crate::error::{AiupError, Result};

static EMBEDDED_CATALOG: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/catalog.deflate"));
static EMBEDDED_PARSED: OnceLock<Arc<Catalog>> = OnceLock::new();

#[derive(Deserialize)]
struct EmbeddedTsvs {
    manifest: String,
    platforms: String,
    categories: String,
    tool_meta: String,
}

struct DiskCatalogPaths {
    manifest: PathBuf,
    platforms: PathBuf,
    categories: PathBuf,
    tool_meta: PathBuf,
}

pub fn load(cfg: &Config) -> Result<Catalog> {
    if let Some(dir) = cfg.catalog_dir.as_deref() {
        return load_from_dir(dir);
    }
    load_embedded()
}

pub fn load_arc(cfg: &Config) -> Result<Arc<Catalog>> {
    if let Some(dir) = cfg.catalog_dir.as_deref() {
        return Ok(Arc::new(load_from_dir(dir)?));
    }
    load_embedded_arc()
}

pub fn load_embedded_arc() -> Result<Arc<Catalog>> {
    if let Some(cached) = EMBEDDED_PARSED.get() {
        return Ok(Arc::clone(cached));
    }
    let decoder = DeflateDecoder::new(EMBEDDED_CATALOG);
    let bundle: EmbeddedTsvs = serde_json::from_reader(decoder).map_err(|err| {
        AiupError::Catalog(format!("failed to decode embedded catalog: {err}"))
    })?;
    let catalog = Arc::new(loader::parse_all(
        &bundle.manifest,
        Some(&bundle.platforms),
        &bundle.categories,
        &bundle.tool_meta,
        Some(AIUP_VERSION),
    )?);
    Ok(Arc::clone(EMBEDDED_PARSED.get_or_init(|| catalog)))
}

pub fn load_embedded() -> Result<Catalog> {
    Ok((*load_embedded_arc()?).clone())
}

pub fn load_from_dir(dir: &Path) -> Result<Catalog> {
    let paths = resolve_disk_paths(dir);
    let manifest = read_catalog_file(&paths.manifest, "macos/catalog/manifest.tsv")?;
    let platforms = if paths.platforms.is_file() {
        Some(read_catalog_file(&paths.platforms, "catalog/platforms.tsv")?)
    } else {
        None
    };
    let categories = read_catalog_file(&paths.categories, "catalog/categories.tsv")?;
    let tool_meta = read_catalog_file(&paths.tool_meta, "catalog/tool-meta.tsv")?;
    loader::parse_all(
        &manifest,
        platforms.as_deref(),
        &categories,
        &tool_meta,
        None,
    )
}

fn resolve_disk_paths(dir: &Path) -> DiskCatalogPaths {
    // Support three layouts for AIUP_CATALOG_DIR / cfg.catalog_dir:
    // 1. Flat directory containing all four TSV files directly.
    // 2. Repo root containing macos/catalog/manifest.tsv and catalog/*.tsv.
    // 3. The catalog/ directory itself, with ../macos/catalog/manifest.tsv (Python parity).
    if dir.join("manifest.tsv").is_file() {
        return DiskCatalogPaths {
            manifest: dir.join("manifest.tsv"),
            platforms: dir.join("platforms.tsv"),
            categories: dir.join("categories.tsv"),
            tool_meta: dir.join("tool-meta.tsv"),
        };
    }
    if dir.join("macos").join("catalog").join("manifest.tsv").is_file() {
        let catalog_dir = dir.join("catalog");
        return DiskCatalogPaths {
            manifest: dir.join("macos").join("catalog").join("manifest.tsv"),
            platforms: catalog_dir.join("platforms.tsv"),
            categories: catalog_dir.join("categories.tsv"),
            tool_meta: catalog_dir.join("tool-meta.tsv"),
        };
    }
    let parent_manifest = dir
        .parent()
        .map(|p| p.join("macos").join("catalog").join("manifest.tsv"))
        .unwrap_or_else(|| dir.join("manifest.tsv"));
    DiskCatalogPaths {
        manifest: parent_manifest,
        platforms: dir.join("platforms.tsv"),
        categories: dir.join("categories.tsv"),
        tool_meta: dir.join("tool-meta.tsv"),
    }
}

fn read_catalog_file(path: &Path, label: &str) -> Result<String> {
    fs::read_to_string(path).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            AiupError::Catalog(format!("catalog file not found: {}", path.display()))
        } else {
            AiupError::Catalog(format!("could not read {label} ({}): {err}", path.display()))
        }
    })
}
