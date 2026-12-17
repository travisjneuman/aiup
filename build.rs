use std::collections::HashSet;
use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use flate2::Compression;
use flate2::write::DeflateEncoder;
use serde::Serialize;
use sha2::{Digest, Sha256};

const VERSION_HEADER: &str = "# aiup-runtime-version:";
const VALID_LIFECYCLES: &[&str] = &["active", "maintenance", "sunset", "archived"];
const VALID_KINDS: &[&str] = &[
    "brew-formula", "brew-cask", "aiup-npm", "uv-tool", "curl-installer", "app", "special",
];
const PSEUDO_CATEGORIES: &[&str] = &["updates", "packages", "detected"];

#[derive(Serialize)]
struct EmbeddedTsvs {
    manifest: String,
    platforms: String,
    categories: String,
    tool_meta: String,
}

fn main() {
    let manifest_dir =
        PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is not set"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR is not set"));

    let rel_manifest = "macos/catalog/manifest.tsv";
    let rel_platforms = "catalog/platforms.tsv";
    let rel_categories = "catalog/categories.tsv";
    let rel_tool_meta = "catalog/tool-meta.tsv";

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={rel_manifest}");
    println!("cargo:rerun-if-changed={rel_platforms}");
    println!("cargo:rerun-if-changed={rel_categories}");
    println!("cargo:rerun-if-changed={rel_tool_meta}");

    let manifest_bytes = read_bytes(&manifest_dir.join(rel_manifest), rel_manifest);
    let manifest_sha256 = sha256_hex(&manifest_bytes);
    let manifest = decode_utf8_lf(manifest_bytes, rel_manifest);
    let platforms = decode_utf8_lf(
        read_bytes(&manifest_dir.join(rel_platforms), rel_platforms),
        rel_platforms,
    );
    let categories = decode_utf8_lf(
        read_bytes(&manifest_dir.join(rel_categories), rel_categories),
        rel_categories,
    );
    let tool_meta = decode_utf8_lf(
        read_bytes(&manifest_dir.join(rel_tool_meta), rel_tool_meta),
        rel_tool_meta,
    );

    let manifest_version = parse_version_header(&manifest, rel_manifest);
    let platforms_version = parse_version_header(&platforms, rel_platforms);
    if manifest_version != platforms_version {
        panic!(
            "catalog version mismatch: {rel_manifest} has '{manifest_version}', \
             {rel_platforms} has '{platforms_version}'"
        );
    }

    let category_ids = validate_categories(&categories, rel_categories);
    let manifest_ids = validate_manifest(&manifest, rel_manifest, &category_ids);
    validate_platforms(&platforms, rel_platforms, &manifest_ids);
    validate_tool_meta(&tool_meta, rel_tool_meta, &manifest_ids);

    println!("cargo:rustc-env=AIUP_VERSION={manifest_version}");
    println!("cargo:rustc-env=CATALOG_MANIFEST_SHA256={manifest_sha256}");

    let bundle = EmbeddedTsvs {
        manifest,
        platforms,
        categories,
        tool_meta,
    };
    let json_bytes =
        serde_json::to_vec(&bundle).expect("failed to serialize embedded catalog TSVs");

    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::best());
    encoder
        .write_all(&json_bytes)
        .expect("failed to compress embedded catalog TSVs");
    let compressed = encoder
        .finish()
        .expect("failed to finish deflate stream for catalog TSVs");

    let dest = out_dir.join("catalog.deflate");
    fs::write(&dest, compressed)
        .unwrap_or_else(|err| panic!("failed to write {}: {err}", dest.display()));
}

fn read_bytes(path: &Path, label: &str) -> Vec<u8> {
    fs::read(path).unwrap_or_else(|err| panic!("failed to read {label} ({}): {err}", path.display()))
}

fn decode_utf8_lf(bytes: Vec<u8>, label: &str) -> String {
    let text = String::from_utf8(bytes)
        .unwrap_or_else(|err| panic!("{label}: invalid UTF-8: {err}"));
    if text.contains('\r') {
        panic!("{label}: has Windows line endings (CR); it must use LF");
    }
    text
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

fn parse_version_header(text: &str, label: &str) -> String {
    let mut found: Option<String> = None;
    for (idx, line) in text.split('\n').enumerate() {
        if let Some(rest) = line.strip_prefix(VERSION_HEADER) {
            if found.is_some() {
                panic!(
                    "{label} line {}: duplicate '{VERSION_HEADER}' header",
                    idx + 1
                );
            }
            let trimmed = rest.trim();
            if trimmed.is_empty() {
                panic!("{label} line {}: empty '{VERSION_HEADER}' header", idx + 1);
            }
            if !is_valid_release_version(trimmed) {
                panic!(
                    "{label} line {}: invalid '{VERSION_HEADER}' version '{trimmed}'",
                    idx + 1
                );
            }
            found = Some(trimmed.to_string());
        }
    }
    found.unwrap_or_else(|| panic!("{label}: missing '{VERSION_HEADER}' header"))
}

fn is_valid_release_version(version: &str) -> bool {
    !version.is_empty()
        && version.len() <= 64
        && version.as_bytes().first().is_some_and(u8::is_ascii_digit)
        && version
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'+'))
}

fn data_rows(text: &str) -> impl Iterator<Item = (usize, Vec<&str>)> {
    text.split('\n')
        .enumerate()
        .filter_map(|(idx, line)| {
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
) -> Vec<&'a str> {
    while cells.len() > width && cells.last() == Some(&"") {
        cells.pop();
    }
    if cells.len() > width {
        panic!(
            "{where_loc}: {} columns, expected at most {width}",
            cells.len()
        );
    }
    if cells.len() < width - optional_tail {
        panic!(
            "{where_loc}: {} columns, expected at least {}",
            cells.len(),
            width - optional_tail
        );
    }
    while cells.len() < width {
        cells.push("");
    }
    cells
}

fn validate_categories(text: &str, label: &str) -> HashSet<String> {
    let mut seen = HashSet::new();
    for (line_no, cells) in data_rows(text) {
        let where_loc = format!("{label} line {line_no}");
        let c = fit_columns(cells, 5, 1, &where_loc);
        let id = c[0];
        if id.is_empty() {
            panic!("{where_loc}: empty category id");
        }
        if !seen.insert(id.to_string()) {
            panic!("{where_loc}: duplicate category id '{id}'");
        }
        if c[1].is_empty() || !c[1].bytes().all(|b| b.is_ascii_digit()) {
            panic!("{where_loc}: category '{id}' needs a numeric order");
        }
        if c[2].is_empty() {
            panic!("{where_loc}: category '{id}' needs a name");
        }
    }
    if seen.is_empty() {
        panic!("{label}: has no categories");
    }
    seen
}

fn validate_manifest(
    text: &str,
    label: &str,
    category_ids: &HashSet<String>,
) -> HashSet<String> {
    let mut seen = HashSet::new();
    for (line_no, cells) in data_rows(text) {
        let where_loc = format!("{label} line {line_no}");
        let c = fit_columns(cells, 8, 2, &where_loc);
        let id = c[0];
        let category = c[1];
        let kind = c[2];
        let lifecycle = c[3];
        let tool_label = c[4];
        let docs = c[5];

        if id.is_empty() {
            panic!("{where_loc}: empty tool id");
        }
        if !seen.insert(id.to_string()) {
            panic!("{where_loc}: duplicate tool id '{id}'");
        }
        if category.is_empty() || kind.is_empty() || tool_label.is_empty() || docs.is_empty() {
            panic!("{where_loc}: row for '{id}' needs category, kind, label and docs URL");
        }
        if !category_ids.contains(category) || PSEUDO_CATEGORIES.contains(&category) {
            panic!(
                "{where_loc}: '{id}' has unknown or pseudo category '{category}'"
            );
        }
        if !VALID_KINDS.contains(&kind) {
            panic!("{where_loc}: '{id}' has invalid kind '{kind}'");
        }
        if !VALID_LIFECYCLES.contains(&lifecycle) {
            panic!("{where_loc}: '{id}' has invalid lifecycle '{lifecycle}'");
        }
        if !docs.starts_with("https://") || docs.len() <= "https://".len() || docs.contains(' ') {
            panic!("{where_loc}: '{id}' has invalid docs URL '{docs}' (must be https://)");
        }
    }
    if seen.is_empty() {
        panic!("{label}: has no tools");
    }
    seen
}

fn validate_platforms(text: &str, label: &str, manifest_ids: &HashSet<String>) {
    let mut seen = HashSet::new();
    for (line_no, cells) in data_rows(text) {
        let where_loc = format!("{label} line {line_no}");
        let c = fit_columns(cells, 15, 1, &where_loc);
        let id = c[0];
        if !manifest_ids.contains(id) {
            panic!("{where_loc}: id '{id}' is not in manifest.tsv");
        }
        if !seen.insert(id.to_string()) {
            panic!("{where_loc}: duplicate id '{id}'");
        }
    }
    if seen.is_empty() {
        panic!("{label}: has no platform rows");
    }
}

fn validate_tool_meta(text: &str, label: &str, manifest_ids: &HashSet<String>) {
    let mut seen = HashSet::new();
    for (line_no, cells) in data_rows(text) {
        let where_loc = format!("{label} line {line_no}");
        let c = fit_columns(cells, 6, 5, &where_loc);
        let id = c[0];
        if !manifest_ids.contains(id) {
            panic!("{where_loc}: id '{id}' is not in manifest.tsv");
        }
        if !seen.insert(id.to_string()) {
            panic!("{where_loc}: duplicate id '{id}'");
        }
    }
}
