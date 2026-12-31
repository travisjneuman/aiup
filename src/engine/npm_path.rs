//! Command visibility after a successful npm provider step.

use std::fs;
use std::path::Path;

use crate::error::{AiupError, Result};
use crate::model::{Action, Installed, PlatformKind};
use crate::paths::Paths;
use crate::providers::lang_js::{npm_modules, package_dir};

pub(super) fn finish(paths: &Paths, action: &Action, installed: Option<&Installed>, result: &str) -> Result<()> {
    // A custom updater can keep the catalog channel. Require the npm provider's
    // single global operation and the configured prefix as well.
    let [step] = action.steps.as_slice() else { return Ok(()) };
    let name = if action.target.spec.is_empty() { &action.target.id } else { &action.target.spec };
    let removing = action.kind == "remove";
    let verb = if removing { "uninstall" } else { "install" };
    let package = if removing { name.clone() } else { format!("{name}@latest") };
    if !action.result.is_empty() || step.reports_state
        || !matches!(step.args.as_slice(), [op, flag, prefix, global, .., end, spec]
            if op == verb && flag == "--prefix" && Path::new(prefix) == paths.npm_prefix
                && global == "-g" && end == "--" && spec == &package)
    {
        return Ok(());
    }

    let package_path = |prefix: &Path| package_dir(&npm_modules(prefix, PlatformKind::current()), name);
    let folder = package_path(&paths.npm_prefix);
    if removing {
        // The provider may still see another copy outside our prefix.
        #[cfg(unix)]
        if (result == "removed" || installed.is_some_and(|copy| copy.path.as_deref().is_some_and(|p| p != folder)))
            && !folder.try_exists()?
        {
            unix::sync(paths, name, None)?;
        }
        return Ok(());
    }
    // The planner renames a provider install to migrate for channel switches.
    if !matches!(action.kind.as_str(), "install" | "update" | "migrate")
        || !matches!(result, "installed" | "updated" | "unchanged")
    {
        return Ok(());
    }
    let Some(after) = installed else { return Ok(()) };
    if after.path.as_deref() != Some(folder.as_path()) || !after.detail.is_empty()
        || fs::canonicalize(&folder)? != package_path(&fs::canonicalize(&paths.npm_prefix)?)
    {
        return Err(AiupError::Other("Could not confirm a managed npm package.".into()));
    }
    #[cfg(unix)]
    unix::sync(paths, name, Some(&folder))?;
    #[cfg(windows)]
    add_user_path(&std::path::absolute(paths.npm_bin())?)?;
    Ok(())
}

#[cfg(unix)]
mod unix {
    use super::*;
    use serde_json::Value;
    use sha2::{Digest, Sha256};
    use std::collections::BTreeMap;
    use std::io::{ErrorKind, Read};
    use std::os::unix::fs::{MetadataExt, symlink};
    use std::path::Component;

    fn command_name(name: &str) -> bool {
        !name.is_empty() && !name.starts_with(['.', '-'])
            && name.bytes().all(|c| c.is_ascii_alphanumeric() || b"._-+~".contains(&c))
    }

    fn commands(folder: &Path, name: &str) -> Result<BTreeMap<String, String>> {
        let manifest = folder.join("package.json");
        if !fs::symlink_metadata(&manifest)?.is_file() {
            return Err(AiupError::Other("Expected a regular npm package manifest.".into()));
        }
        let json: Value = serde_json::from_reader(fs::File::open(manifest)?.take(1024 * 1024))?;
        if json["name"].as_str() != Some(name) {
            return Err(AiupError::Other("The npm package name did not match.".into()));
        }
        match &json["bin"] {
            Value::Null => Ok(BTreeMap::new()),
            Value::String(path) => Ok(BTreeMap::from([(name.rsplit('/').next().unwrap_or(name).into(), path.clone())])),
            bins => Ok(serde_json::from_value(bins.clone())?),
        }
    }

    fn verify(folder: &Path, source: &Path, entry: &str) -> Result<()> {
        let invalid = || AiupError::Other(format!("Could not verify npm command {}.", source.display()));
        if !Path::new(entry).components().all(|c| matches!(c, Component::CurDir | Component::Normal(_))) {
            return Err(invalid());
        }
        let target = fs::canonicalize(folder.join(entry))?;
        let meta = fs::metadata(&target)?;
        if !target.starts_with(fs::canonicalize(folder)?) || !meta.is_file() || meta.mode() & 0o111 == 0
            || fs::canonicalize(source)? != target
        {
            return Err(invalid());
        }
        Ok(())
    }

    // Target equality alone would claim links the user made by hand.
    type Identity = (u64, u64, i64, i64);
    fn identity(link: &Path, source: &Path) -> Result<Option<Identity>> {
        let meta = match fs::symlink_metadata(link) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            other => other?,
        };
        Ok((meta.is_symlink() && fs::read_link(link)? == source)
            .then(|| (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec())))
    }

    const RECORD_LIMIT: usize = 1024 * 1024;

    fn check_size(data: &[u8]) -> Result<()> {
        if data.len() > RECORD_LIMIT {
            return Err(AiupError::Other("The npm link record is too large.".into()));
        }
        Ok(())
    }

    pub(super) fn sync(paths: &Paths, name: &str, folder: Option<&Path>) -> Result<()> {
        let bin = std::path::absolute(paths.npm_bin())?;
        let local = std::path::absolute(&paths.local_bin)?;
        let mut hash = Sha256::new();
        for part in [bin.as_os_str(), local.as_os_str(), std::ffi::OsStr::new(name)] {
            hash.update(part.as_encoded_bytes());
            hash.update([0]);
        }
        let record = paths.state_dir.join("npm-links").join(format!("{:x}.json", hash.finalize()));
        let mut owned: BTreeMap<String, Identity> = match fs::File::open(&record) {
            Ok(file) => {
                let mut data = Vec::new();
                file.take(RECORD_LIMIT as u64 + 1).read_to_end(&mut data)?;
                check_size(&data)?;
                serde_json::from_slice(&data)?
            }
            Err(e) if e.kind() == ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(e.into()),
        };
        let original = owned.clone();
        let mut problems = Vec::new();
        // A failed verification does not mean the package dropped the command.
        let bins = folder.map(|dir| commands(dir, name)).transpose()?.unwrap_or_default();
        for (cmd, id) in &original {
            if !command_name(cmd) { continue; }
            let link = local.join(cmd);
            if identity(&link, &bin.join(cmd))? != Some(*id) {
                owned.remove(cmd);
            } else if !bins.contains_key(cmd) {
                fs::remove_file(link)?;
                owned.remove(cmd);
            }
        }
        for (cmd, entry) in &bins {
            if !command_name(cmd) {
                problems.push("Unsafe npm command name.".into());
                continue;
            }
            let source = bin.join(cmd);
            if let Some(folder) = folder {
                if let Err(e) = verify(folder, &source, entry) {
                    problems.push(format!("{cmd}: {e}"));
                    continue;
                }
            }
            let mut expose = || -> Result<()> {
                let link = local.join(cmd);
                if fs::canonicalize(&link).ok() == Some(fs::canonicalize(&source)?) {
                    return Ok(());
                }
                fs::create_dir_all(&local)?;
                symlink(&source, &link).map_err(|e| AiupError::Other(format!("{}: {e}", link.display())))?;
                let id = identity(&link, &source)?.ok_or_else(|| AiupError::Other("The npm link changed.".into()))?;
                owned.insert(cmd.clone(), id);
                Ok(())
            };
            if let Err(e) = expose() { problems.push(e.to_string()); }
        }
        if owned != original {
            if owned.is_empty() {
                fs::remove_file(record)?;
            } else if let Err(e) = (|| -> Result<()> {
                let data = serde_json::to_vec(&owned)?;
                check_size(&data)?;
                Paths::write_private_atomic(&record, &data)
            })() {
                // Don't leave new links without a record for the next uninstall.
                for (cmd, id) in &owned {
                    let link = local.join(cmd);
                    if original.get(cmd) != Some(id) && identity(&link, &bin.join(cmd))? == Some(*id) {
                        fs::remove_file(link)?;
                    }
                }
                return Err(e);
            }
        }
        if problems.is_empty() { Ok(()) } else { Err(AiupError::Other(problems.join(" "))) }
    }
}

#[cfg(windows)]
fn add_user_path(dir: &Path) -> Result<()> {
    let invalid = || AiupError::Other("Cannot safely append the npm prefix to the user PATH.".into());
    let prefix = dir.to_str().ok_or_else(invalid)?;
    if prefix.trim() != prefix || prefix.contains([';', '"', '\0', '\r', '\n', '%']) || !dir.is_dir() {
        return Err(invalid());
    }
    crate::platform::setup_path(&[dir.to_owned()])?;
    Ok(())
}
