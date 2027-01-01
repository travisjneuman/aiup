//! Linux package manager inventory, update discovery, and action planning.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use serde_json::Value;

use crate::error::{AiupError, Result};
use crate::model::{
    Action, ExecutionLane, Installed, Latest, PackageRecord, PlatformKind, Privilege,
    RebootStatus, Step, Target,
};
use crate::platform::{
    proc::{RunOptions, RunOutput, run_command},
    which,
};
use crate::versions::{alpm_vercmp, dpkg_vercmp, extract_semver_like, rpm_vercmp};

use super::{
    BoxFuture, Provider, ProviderContext, empty_action, is_transport_last, make_step,
    single_step_action,
};

const PACMAN_CONF: &str = "/etc/pacman.conf";
const DPKG_STATUS: &str = "/var/lib/dpkg/status";
const APT_EXTENDED_STATES: &str = "/var/lib/apt/extended_states";
const NIX_FEATURES: &[&str] = &["--extra-experimental-features", "nix-command flakes"];
const UPDATE_TIMEOUT: u64 = 7200;

type Packages = HashMap<String, PackageRecord>;
type Updates = HashMap<String, String>;

#[derive(Clone, Copy)]
enum LinuxProvider {
    Pacman,
    Aur,
    Apt,
    Dnf,
    Zypper,
    Fwupd,
    Flatpak,
    Snap,
    Nix,
}

/// Returns the Linux system providers in execution order.
pub fn providers() -> Vec<Arc<dyn Provider>> {
    use LinuxProvider::*;

    [Pacman, Aur, Apt, Dnf, Zypper, Fwupd, Flatpak, Snap, Nix]
        .into_iter()
        .map(|provider| -> Arc<dyn Provider> { Arc::new(provider) })
        .collect()
}

impl Provider for LinuxProvider {
    fn name(&self) -> &'static str {
        match self {
            Self::Pacman => "pacman",
            Self::Aur => "aur",
            Self::Apt => "apt",
            Self::Dnf => "dnf",
            Self::Zypper => "zypper",
            Self::Fwupd => "fwupd",
            Self::Flatpak => "flatpak",
            Self::Snap => "snap",
            Self::Nix => "nix",
        }
    }

    fn is_available<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            if ctx.platform != PlatformKind::Linux {
                return false;
            }
            match self {
                Self::Pacman => pacman_present(ctx).await,
                Self::Aur => aur_available(ctx).await,
                Self::Apt => which("apt-get").is_some() && Path::new(DPKG_STATUS).is_file(),
                Self::Dnf => dnf_program().is_some() && !Path::new("/run/ostree-booted").exists(),
                Self::Zypper => which("zypper").is_some(),
                Self::Fwupd => which("fwupdmgr").is_some(),
                Self::Flatpak => which("flatpak").is_some(),
                Self::Snap => which("snap").is_some(),
                Self::Nix => which("nix").is_some() || which("nix-env").is_some(),
            }
        })
    }

    fn installed<'a>(
        &'a self,
        ctx: &'a ProviderContext,
        target: &'a Target,
    ) -> BoxFuture<'a, Result<Option<Installed>>> {
        Box::pin(async move {
            if matches!(self, Self::Fwupd) {
                return firmware_installed(ctx).await;
            }
            if matches!(self, Self::Nix) {
                let profile = nix_profile(ctx).await?;
                return Ok(nix_entry(&profile, target).map(|entry| installed_from(&entry.package)));
            }
            let name = self.package_name(target);
            let packages = self.packages(ctx).await?;
            let package = match packages.get(name) {
                Some(package) => Some(package),
                None if matches!(self, Self::Apt) => {
                    if let Some((base, arch)) = name.split_once(':') {
                        if arch == debian_arch(ctx).await.as_str() {
                            packages.get(base)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                }
                None => None,
            };
            Ok(package.map(installed_from))
        })
    }

    fn latest<'a>(
        &'a self,
        ctx: &'a ProviderContext,
        target: &'a Target,
    ) -> BoxFuture<'a, Result<Option<Latest>>> {
        Box::pin(async move {
            let name = self.package_name(target);
            let version = match self {
                Self::Aur if is_vcs(name) => None,
                Self::Aur => {
                    let foreign = foreign_packages(ctx).await?;
                    if foreign.contains(name) {
                        aur_versions(ctx).await?.get(name).cloned()
                    } else {
                        let key = format!("provider:aur:latest:{name}");
                        ctx.memo.get_or_try_init(&key, || async {
                            Ok(ctx.net.aur_rpc_info(&[name.to_owned()]).await?.remove(name))
                        }).await?.as_ref().clone()
                    }
                }
                Self::Nix => nix_latest(ctx, target).await?,
                Self::Fwupd => return Ok(None),
                _ => {
                    let updates = self.pending_updates(ctx).await?;
                    let pending = match updates.get(name) {
                        Some(version) => Some(version),
                        None if matches!(self, Self::Apt) => {
                            if let Some((base, arch)) = name.split_once(':') {
                                if arch == debian_arch(ctx).await.as_str() {
                                    updates.get(base)
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        }
                        None => None,
                    };
                    if let Some(version) = pending {
                        Some(version.clone())
                    } else if let Some(installed) = self.installed(ctx, target).await? {
                        Some(installed.version)
                    } else {
                        match self {
                            Self::Pacman => {
                                let target_spec = spec(target);
                                let key = format!("provider:pacman:latest:{target_spec}");
                                ctx.memo.get_or_try_init(&key, || async {
                                    let output = read(ctx, "pacman", &["-Si", "--", target_spec]).await?;
                                    Ok(field_value(&output, "Version"))
                                }).await?.as_ref().clone()
                            }
                            Self::Apt => {
                                let key = format!("provider:apt:latest:{name}");
                                ctx.memo.get_or_try_init(&key, || async {
                                    let output = read(ctx, "apt-cache", &["policy", "--", name]).await?;
                                    Ok(field_value(&output, "Candidate").filter(|v| v != "(none)"))
                                }).await?.as_ref().clone()
                            }
                            _ => None,
                        }
                    }
                }
            };
            Ok(version.filter(|v| !v.is_empty()).map(|version| Latest {
                version,
                source: self.name().to_owned(),
                checked: true,
                ..Latest::default()
            }))
        })
    }

    fn outdated<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, Result<Updates>> {
        Box::pin(async move { Ok(self.pending_updates(ctx).await?.as_ref().clone()) })
    }

    fn extras<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, Result<Vec<PackageRecord>>> {
        Box::pin(async move {
            let packages = self.packages(ctx).await?;
            let mut records: Vec<_> = packages.values().cloned().collect();
            records.sort_unstable_by(|a, b| a.name.cmp(&b.name));
            Ok(records)
        })
    }

    fn install<'a>(
        &'a self,
        ctx: &'a ProviderContext,
        target: &'a Target,
    ) -> BoxFuture<'a, Result<Action>> {
        Box::pin(self.package_action(ctx, target, "install"))
    }

    fn update<'a>(
        &'a self,
        ctx: &'a ProviderContext,
        target: &'a Target,
    ) -> BoxFuture<'a, Result<Action>> {
        Box::pin(self.package_action(ctx, target, "update"))
    }

    fn remove<'a>(
        &'a self,
        ctx: &'a ProviderContext,
        target: &'a Target,
    ) -> BoxFuture<'a, Result<Action>> {
        Box::pin(self.package_action(ctx, target, "remove"))
    }

    fn system_upgrade<'a>(
        &'a self,
        ctx: &'a ProviderContext,
    ) -> BoxFuture<'a, Result<Option<Action>>> {
        Box::pin(async move {
            if !self.is_available(ctx).await {
                return Ok(None);
            }

            let target = Target {
                id: format!("system:{}", self.name()),
                channel: self.name().to_owned(),
                spec: self.name().to_owned(),
                label: self.name().to_owned(),
                is_system: true,
                ..Target::default()
            };
            let steps = match self {
                Self::Pacman if omarchy(ctx).await => vec![omarchy_step(ctx.interactive)],
                Self::Pacman => vec![step("pacman", &["-Syu", "--noconfirm"], Privilege::Sudo)],
                Self::Aur => {
                    let foreign = foreign_packages(ctx).await?;
                    if foreign.is_empty() {
                        return Ok(None);
                    }
                    if !ctx.interactive && !foreign.iter().any(|name| is_vcs(name)) {
                        // A failed RPC is an unknown update state. Let the helper check it.
                        if self.pending_updates(ctx).await.is_ok_and(|updates| updates.is_empty()) {
                            return Ok(None);
                        }
                    }
                    let review = aur_review(ctx).await;
                    if review && !ctx.interactive {
                        return Ok(Some(deferred(&target, "update", "AUR review needs a terminal.")));
                    }
                    let helper = required_program(aur_helper(), "paru or yay")?;
                    vec![aur_step(ctx, helper, &["-Sua"], None, review)]
                }
                Self::Apt => vec![
                    apt_step(&["update"]),
                    apt_step(&["upgrade", "--with-new-pkgs", "-y"]),
                ],
                Self::Dnf => {
                    let manager = required_program(dnf_program(), "dnf5 or dnf")?;
                    vec![step(manager, &["upgrade", "-y"], Privilege::Sudo)]
                }
                Self::Zypper => vec![step("zypper", &["--non-interactive", "update"], Privilege::Sudo)],
                Self::Fwupd => {
                    if self.pending_updates(ctx).await?.is_empty() {
                        return Ok(None);
                    }
                    vec![step("fwupdmgr", &[
                        "update", "--no-reboot-check", "-y", "--no-remote-check", "--no-unreported-check",
                    ], Privilege::Sudo)]
                }
                Self::Flatpak => vec![step("flatpak", &["update", "-y", "--noninteractive"], Privilege::None)],
                Self::Snap => vec![step("snap", &["refresh"], Privilege::Sudo)],
                Self::Nix => {
                    let profile = nix_profile(ctx).await?;
                    if profile.modern {
                        vec![nix_step(&["profile", "upgrade", "--all"])]
                    } else {
                        vec![step("nix-env", &["-u"], Privilege::None)]
                    }
                }
            };
            Ok(Some(Action {
                target,
                kind: "update".to_owned(),
                steps,
                lane: ExecutionLane::System,
                ..Action::default()
            }))
        })
    }

    fn reboot_status<'a>(
        &'a self,
        ctx: &'a ProviderContext,
    ) -> BoxFuture<'a, Result<Option<RebootStatus>>> {
        Box::pin(async move {
            if !self.is_available(ctx).await {
                return Ok(None);
            }
            match self {
                Self::Pacman => pacman_reboot(ctx).await,
                Self::Apt => apt_reboot().map(Some),
                Self::Dnf => dnf_reboot(ctx).await,
                Self::Zypper => zypper_reboot(ctx).await,
                Self::Fwupd => firmware_reboot(ctx).await,
                _ => Ok(None),
            }
        })
    }
}

impl LinuxProvider {
    fn package_name<'a>(self, target: &'a Target) -> &'a str {
        let spec = spec(target);
        match self {
            Self::Pacman | Self::Aur => spec.rsplit('/').next().unwrap_or(spec),
            Self::Flatpak => flatpak_ref(spec).1,
            Self::Snap => spec.split_whitespace().next().unwrap_or(""),
            Self::Nix => spec.split_once('#').map_or(spec, |(_, attr)| attr),
            _ => spec,
        }
    }

    async fn packages(self, ctx: &ProviderContext) -> Result<Arc<Packages>> {
        match self {
            Self::Pacman if !Self::Aur.is_available(ctx).await => pacman_local(ctx).await,
            Self::Pacman | Self::Aur => {
                // Both inventories depend on pacman's local and sync databases.
                let key = format!("provider:pacman:{}_inventory", self.name());
                ctx.memo.get_or_try_init(&key, || async {
                    let local = pacman_local(ctx).await?;
                    let foreign = foreign_packages(ctx).await?;
                    Ok(local.values()
                        .filter(|package| foreign.contains(&package.name) == matches!(self, Self::Aur))
                        .cloned()
                        .map(|mut package| {
                            package.manager = self.name().to_owned();
                            (package.name.clone(), package)
                        })
                        .collect())
                }).await
            }
            Self::Apt => apt_local(ctx).await,
            Self::Dnf | Self::Zypper => rpm_packages(ctx, self.name()).await,
            Self::Fwupd => Ok(Arc::new(Packages::new())),
            Self::Flatpak | Self::Snap => {
                let key = format!("provider:{}:inventory", self.name());
                ctx.memo.get_or_try_init(&key, || async {
                    match self {
                        Self::Flatpak => {
                            let output = read_ok(ctx, "flatpak", &[
                                "list", "--app", "--columns=application,version,name",
                            ]).await?;
                            Ok(flatpak_packages(&output))
                        }
                        _ => {
                            let output = read_ok(ctx, "snap", &["list"]).await?;
                            Ok(snap_packages(&output))
                        }
                    }
                }).await
            }
            Self::Nix => {
                let profile = nix_profile(ctx).await?;
                let packages = profile.entries.iter().map(|entry| {
                    (entry.package.name.clone(), entry.package.clone())
                }).collect();
                Ok(Arc::new(packages))
            }
        }
    }

    async fn pending_updates(self, ctx: &ProviderContext) -> Result<Arc<Updates>> {
        let key = if matches!(self, Self::Aur) {
            "provider:pacman:aur_outdated".to_owned()
        } else {
            format!("provider:{}:outdated", self.name())
        };
        ctx.memo.get_or_try_init(&key, || async {
            match self {
                Self::Pacman => pacman_updates(ctx).await,
                Self::Aur => {
                    let local = pacman_local(ctx).await?;
                    let versions = aur_versions(ctx).await?;
                    Ok(versions.iter().filter_map(|(name, version)| {
                        let installed = local.get(name)?;
                        alpm_vercmp(version, &installed.version).is_gt()
                            .then(|| (name.clone(), version.clone()))
                    }).collect())
                }
                Self::Apt => {
                    let output = read_ok(ctx, "apt", &["list", "--upgradable"]).await?;
                    let native = debian_arch(ctx).await;
                    Ok(apt_updates(&output, &native))
                }
                Self::Dnf => {
                    let manager = required_program(dnf_program(), "dnf5 or dnf")?;
                    let output = read(ctx, manager, &["check-update"]).await?;
                    Ok(dnf_updates(&checked(manager, output, &[0, 100])?))
                }
                Self::Zypper => {
                    let output = read_ok(ctx, "zypper", &[
                        "--non-interactive", "--no-refresh", "list-updates",
                    ]).await?;
                    Ok(zypper_updates(&output))
                }
                Self::Fwupd => firmware_updates(ctx).await,
                Self::Flatpak => {
                    let output = read_ok(ctx, "flatpak", &[
                        "remote-ls", "--updates", "--app", "--columns=application,version",
                    ]).await?;
                    Ok(output.lines().filter_map(|line| {
                        let (id, version, _) = flatpak_columns(line)?;
                        Some((id.to_owned(), version.to_owned()))
                    }).collect())
                }
                Self::Snap => {
                    let output = read_ok(ctx, "snap", &["refresh", "--list"]).await?;
                    Ok(snap_table(&output).map(|row| (row[0].to_owned(), row[1].to_owned())).collect())
                }
                Self::Nix => Ok(Updates::new()),
            }
        }).await
    }

    async fn package_action(self, ctx: &ProviderContext, target: &Target, kind: &str) -> Result<Action> {
        let name = self.package_name(target);
        if name.is_empty() || name.starts_with('-') || spec(target).starts_with('-') {
            return Err(AiupError::Usage(format!("invalid {} package specification", self.name())));
        }
        let sudo = Privilege::Sudo;
        let step = match self {
            Self::Pacman => match kind {
                "install" if pacman_install_safe(ctx).await? => {
                    step("pacman", &["-S", "--needed", "--noconfirm", "--", spec(target)], sudo)
                }
                "install" => return Ok(deferred(target, kind, "Upgrade the system before installing this package.")),
                "update" => return Ok(deferred(target, kind, "Run aiup system to update this package.")),
                _ => step("pacman", &["-Rs", "--noconfirm", "--", name], sudo),
            },
            Self::Aur => {
                if omarchy(ctx).await {
                    return Ok(deferred(target, kind, "Omarchy manages AUR updates through aiup system."));
                }
                let helper = required_program(aur_helper(), "paru or yay")?;
                let review = kind != "remove" && aur_review(ctx).await;
                if review && !ctx.interactive {
                    return Ok(deferred(target, kind, "AUR review needs a terminal."));
                }
                let args: &[&str] = match kind {
                    "install" | "update" => &["-S", "--aur", "--needed"],
                    _ => &["-Rs"],
                };
                aur_step(ctx, helper, args, Some(name), review)
            }
            Self::Apt => match kind {
                "install" => apt_step(&["install", "-y", "--no-remove", "--", name]),
                "update" => apt_step(&["install", "--only-upgrade", "-y", "--no-remove", "--", name]),
                _ => apt_step(&["remove", "-y", "--", name]),
            },
            Self::Dnf => {
                let manager = required_program(dnf_program(), "dnf5 or dnf")?;
                let verb = if kind == "update" { "upgrade" } else { kind };
                step(manager, &[verb, "-y", "--", name], sudo)
            }
            Self::Zypper => step("zypper", &["--non-interactive", kind, "--", name], sudo),
            Self::Fwupd if kind == "update" => step(
                "fwupdmgr",
                &["update", "--no-reboot-check", "-y", "--no-remote-check", "--no-unreported-check"],
                sudo,
            ),
            Self::Fwupd => {
                let mut action = empty_action(target, kind, "aiup updates firmware on existing devices.", Some("skipped"));
                action.lane = target_lane(target, name);
                return Ok(action);
            }
            Self::Flatpak => {
                let (remote, id) = flatpak_ref(spec(target));
                if kind == "install" {
                    let Some(scope) = flatpak_remote_scope(ctx, remote).await? else {
                        return Ok(deferred(target, kind, &format!("The Flatpak remote {remote} is missing.")));
                    };
                    step("flatpak", &["install", scope, "-y", "--noninteractive", "--", remote, id], Privilege::None)
                } else {
                    let verb = if kind == "remove" { "uninstall" } else { kind };
                    step("flatpak", &[verb, "-y", "--noninteractive", "--", id], Privilege::None)
                }
            }
            Self::Snap => {
                let mut flags = spec(target).split_whitespace().skip(1);
                let classic = match (flags.next(), flags.next()) {
                    (None, _) => false,
                    (Some("--classic"), None) => true,
                    _ => return Err(AiupError::Usage("unsupported Snap package flag".to_owned())),
                };
                let mut args = vec![match kind {
                    "update" => "refresh",
                    _ => kind,
                }];
                if kind == "install" && classic {
                    args.push("--classic");
                }
                args.extend(["--", name]);
                step("snap", &args, sudo)
            }
            Self::Nix => nix_package_step(ctx, target, kind).await?,
        };
        Ok(single_step_action(target, kind, step, target_lane(target, name)))
    }
}

fn spec(target: &Target) -> &str {
    let spec = target.spec.trim();
    if spec.is_empty() { target.id.trim() } else { spec }
}

fn target_lane(target: &Target, name: &str) -> ExecutionLane {
    let package = name.split_whitespace().next().unwrap_or(name);
    let package = package.rsplit('/').next().unwrap_or(package);
    let package = package.split_once(':').map_or(package, |(name, _)| name);
    if is_transport_last(&target.id, &target.spec) || is_transport_last(&target.id, package) {
        ExecutionLane::TransportLast
    } else if target.channel == "nix" {
        ExecutionLane::User("nix".to_owned())
    } else {
        ExecutionLane::System
    }
}

fn deferred(target: &Target, kind: &str, note: &str) -> Action {
    let mut action = empty_action(target, kind, note, Some("deferred"));
    action.lane = target_lane(target, spec(target));
    action
}

fn required_program(program: Option<&'static str>, expected: &str) -> Result<&'static str> {
    program.ok_or_else(|| AiupError::PlatformUnsupported(format!("{expected} was not found")))
}

fn step(program: &str, args: &[&str], privilege: Privilege) -> Step {
    make_step(
        program,
        args.iter().map(|arg| (*arg).to_owned()).collect(),
        privilege,
        UPDATE_TIMEOUT,
        format!("{program} {}", args.join(" ")),
    )
}

fn apt_step(args: &[&str]) -> Step {
    let mut step = step("apt-get", args, Privilege::Sudo);
    step.env.insert("DEBIAN_FRONTEND".to_owned(), "noninteractive".to_owned());
    step
}

async fn read(ctx: &ProviderContext, program: &str, args: &[&str]) -> Result<RunOutput> {
    let owned_args: Vec<_> = args.iter().map(|arg| (*arg).to_owned()).collect();
    let opts = RunOptions {
        env: vec![("LC_ALL".to_owned(), "C".to_owned())],
        timeout_secs: ctx.config.run_provider_timeout,
        max_bytes: ctx.config.provider_max_bytes,
        detach_tty: true,
        detect_prompts: false,
        ..RunOptions::default()
    };
    run_command(program, &owned_args, &opts, None).await
}

async fn read_ok(ctx: &ProviderContext, program: &str, args: &[&str]) -> Result<String> {
    checked(program, read(ctx, program, args).await?, &[0])
}

fn checked(program: &str, output: RunOutput, codes: &[i32]) -> Result<String> {
    if output.timed_out || output.idle_timed_out {
        return Err(AiupError::Timeout(format!("{program} did not finish in time")));
    }
    if !codes.contains(&output.exit_code) {
        let detail = output.stderr.lines().find(|line| !line.trim().is_empty()).unwrap_or("");
        let status = format!("{program} exited with status {}", output.exit_code);
        return Err(AiupError::Other(if detail.is_empty() {
            status
        } else {
            format!("{status}: {detail}")
        }));
    }
    Ok(output.stdout)
}

fn field_value(output: &RunOutput, field: &str) -> Option<String> {
    if output.exit_code != 0 {
        return None;
    }
    output.stdout.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        (key.trim() == field && !value.trim().is_empty()).then(|| value.trim().to_owned())
    })
}

fn record(manager: &str, name: &str, version: &str, explicit: bool, description: &str) -> PackageRecord {
    PackageRecord {
        manager: manager.to_owned(),
        name: name.to_owned(),
        version: version.to_owned(),
        explicit,
        description: description.to_owned(),
        ..PackageRecord::default()
    }
}

fn installed_from(package: &PackageRecord) -> Installed {
    Installed {
        version: package.version.clone(),
        path: package.path.clone(),
        channel: package.manager.clone(),
        detail: package.description.clone(),
        ..Installed::default()
    }
}

fn read_optional(path: impl AsRef<Path>) -> Result<String> {
    match fs::read(path) {
        Ok(bytes) => Ok(String::from_utf8(bytes)
            .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned())),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(String::new()),
        Err(err) => Err(err.into()),
    }
}

fn first_program(candidates: &[&'static str]) -> Option<&'static str> {
    candidates.iter().copied().find(|program| which(program).is_some())
}

// Arch and Omarchy

fn read_pacman_db_path() -> PathBuf {
    let config = fs::read_to_string(PACMAN_CONF).unwrap_or_default();
    let mut in_options = false;
    let mut path = PathBuf::from("/var/lib/pacman");
    for raw in config.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.starts_with('[') {
            in_options = line == "[options]";
        } else if in_options {
            if let Some(("DBPath", value)) = line.split_once('=').map(|(k, v)| (k.trim(), v.trim())) {
                if value.starts_with('/') {
                    path = PathBuf::from(value);
                }
            }
        }
    }
    path
}

async fn pacman_db_path(ctx: &ProviderContext) -> Arc<PathBuf> {
    ctx.memo.get_or_try_init("linux:pacman_db_path", || async { Ok(read_pacman_db_path()) })
        .await
        .unwrap_or_else(|_| Arc::new(read_pacman_db_path()))
}

async fn pacman_present(ctx: &ProviderContext) -> bool {
    ctx.memo.get_or_try_init("linux:pacman_present", || async {
        let db = pacman_db_path(ctx).await;
        Ok(which("pacman").is_some() && Path::new(PACMAN_CONF).is_file() && db.join("local").is_dir())
    }).await.is_ok_and(|present| *present)
}

fn pacman_desc(text: &str) -> Option<PackageRecord> {
    let mut name = "";
    let mut version = "";
    let mut description = "";
    let mut explicit = true;
    let mut lines = text.lines();
    while let Some(field) = lines.next() {
        match field {
            "%NAME%" => name = lines.next().unwrap_or(""),
            "%VERSION%" => version = lines.next().unwrap_or(""),
            "%DESC%" => description = lines.next().unwrap_or(""),
            "%REASON%" => explicit = lines.next().unwrap_or("").trim() == "0",
            _ => {}
        }
    }
    if name.is_empty() || version.is_empty() {
        return None;
    }
    Some(record("pacman", name, version, explicit, description))
}

fn read_pacman_db(db_path: PathBuf) -> Result<Packages> {
    let mut packages = Packages::new();
    for entry in fs::read_dir(db_path.join("local"))? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        // A package can disappear between readdir and the open during a transaction.
        let text = read_optional(entry.path().join("desc"))?;
        if let Some(package) = pacman_desc(&text) {
            packages.insert(package.name.clone(), package);
        }
    }
    Ok(packages)
}

async fn pacman_local(ctx: &ProviderContext) -> Result<Arc<Packages>> {
    ctx.memo.get_or_try_init("provider:pacman:local_db", || async {
        let db_path = pacman_db_path(ctx).await.as_ref().clone();
        tokio::task::spawn_blocking(move || read_pacman_db(db_path))
            .await
            .map_err(|err| AiupError::Other(format!("could not read pacman database: {err}")))?
    }).await
}

async fn foreign_packages(ctx: &ProviderContext) -> Result<Arc<HashSet<String>>> {
    ctx.memo.get_or_try_init("provider:pacman:foreign", || async {
        let output = read(ctx, "pacman", &["-Qm"]).await?;
        // Pacman exits 1 for an empty query. A diagnostic means the state is unknown.
        let codes: &[i32] = if output.stderr.trim().is_empty() { &[0, 1] } else { &[0] };
        let output = checked("pacman", output, codes)?;
        Ok(output.lines().filter_map(|line| {
            let mut fields = line.split_whitespace();
            let name = fields.next()?;
            fields.next()?;
            Some(name.to_owned())
        }).collect())
    }).await
}

async fn omarchy(ctx: &ProviderContext) -> bool {
    ctx.memo.get_or_try_init("linux:omarchy", || async {
        Ok(which("omarchy").is_some()
            && (Path::new("/etc/omarchy").is_dir()
                || Path::new("/usr/share/omarchy").is_dir()
                || ["/etc/pacman.d/hooks", "/usr/share/libalpm/hooks"].iter().any(|directory| {
                    Path::new(directory).join("00-omarchy-update-guard.hook").is_file()
                })
                || fs::read_to_string("/etc/os-release").is_ok_and(|contents| {
                    contents.lines().any(|line| {
                        line.strip_prefix("ID=").is_some_and(|id| id.trim_matches('"') == "omarchy")
                    })
                })))
    }).await.is_ok_and(|present| *present)
}

fn omarchy_step(interactive: bool) -> Step {
    let command = if interactive { "omarchy update -y" } else { "omarchy update -y </dev/null" };
    let mut step = step("bash", &["-lc", command], Privilege::HelperSudo);
    if !interactive {
        // Omarchy's logging wrapper creates a PTY, which enables its reboot and orphan prompts.
        step.env.insert("OMARCHY_UPDATE_LOGGED".to_owned(), "1".to_owned());
    }
    step.needs_tty = interactive;
    step
}

fn parse_pacman_updates(output: &str) -> Updates {
    output.lines().filter_map(|line| {
        let mut parts = line.split_whitespace();
        let (name, _, "->", new) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?) else {
            return None;
        };
        (!line.contains("[ignored]")).then(|| (name.to_owned(), new.to_owned()))
    }).collect()
}

async fn pacman_checkupdates(ctx: &ProviderContext) -> Result<Arc<Option<Updates>>> {
    ctx.memo.get_or_try_init("provider:pacman:checkupdates", || async {
        if which("checkupdates").is_none() {
            return Ok(None);
        }
        let Ok(output) = read(ctx, "checkupdates", &["--nocolor"]).await else {
            return Ok(None);
        };
        let Ok(output) = checked("checkupdates", output, &[0, 2]) else {
            return Ok(None);
        };
        Ok(Some(parse_pacman_updates(&output)))
    }).await
}

async fn pacman_sync_updates(ctx: &ProviderContext) -> Result<Arc<Updates>> {
    ctx.memo.get_or_try_init("provider:pacman:sync_updates", || async {
        let output = read(ctx, "pacman", &["-Qu"]).await?;
        let codes: &[i32] = if output.stderr.trim().is_empty() { &[0, 1] } else { &[0] };
        Ok(parse_pacman_updates(&checked("pacman", output, codes)?))
    }).await
}

async fn pacman_updates(ctx: &ProviderContext) -> Result<Updates> {
    if let Ok(mirror) = pacman_checkupdates(ctx).await {
        if let Some(updates) = mirror.as_ref() {
            return Ok(updates.clone());
        }
    }
    Ok(pacman_sync_updates(ctx).await?.as_ref().clone())
}

async fn pacman_install_safe(ctx: &ProviderContext) -> Result<bool> {
    if !pacman_sync_updates(ctx).await?.is_empty() {
        return Ok(false);
    }
    if let Ok(mirror) = pacman_checkupdates(ctx).await {
        if let Some(updates) = mirror.as_ref() {
            return Ok(updates.is_empty());
        }
    }
    let sync = pacman_db_path(ctx).await.join("sync");
    let newest = fs::read_dir(sync).into_iter().flatten().flatten()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "db"))
        .filter_map(|entry| entry.metadata().ok()?.modified().ok())
        .max();
    Ok(newest.and_then(|stamp| SystemTime::now().duration_since(stamp).ok())
        .is_some_and(|age| age < Duration::from_secs(86_400)))
}

async fn pacman_reboot(ctx: &ProviderContext) -> Result<Option<RebootStatus>> {
    let release = read_ok(ctx, "uname", &["-r"]).await?;
    let release = release.trim();
    if release.is_empty() {
        return Ok(None);
    }
    let modules = Path::new("/usr/lib/modules");
    let running = modules.join(release);
    let is_kernel_dir = |path: &Path| {
        ["modules.dep", "vmlinuz", "kernel", "pkgbase"].iter().any(|file| path.join(file).exists())
    };
    if is_kernel_dir(&running) {
        return Ok(Some(RebootStatus::default()));
    }
    match fs::read_dir(modules) {
        Ok(entries) => {
            if entries.filter_map(|entry| entry.ok()).any(|entry| is_kernel_dir(&entry.path())) {
                return Ok(Some(reboot(true, format!("The running kernel {release} is no longer installed."))));
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }

    let package = if release.ends_with("-lts") {
        "linux-lts"
    } else if release.ends_with("-zen") {
        "linux-zen"
    } else if release.contains("-arch") {
        "linux"
    } else {
        return Ok(Some(RebootStatus::default()));
    };
    let local = pacman_local(ctx).await?;
    let Some(kernel) = local.get(package) else {
        return Ok(Some(RebootStatus::default()));
    };
    let installed = kernel.version.split_once(':').map_or(kernel.version.as_str(), |(_, value)| value);
    let running = match package {
        "linux-lts" => release.trim_end_matches("-lts").to_owned(),
        "linux-zen" => release.trim_end_matches("-zen").replacen("-zen", ".zen", 1),
        _ => release.replacen("-arch", ".arch", 1),
    };
    let needed = alpm_vercmp(installed, &running).is_gt();
    Ok(Some(reboot(needed, if needed {
        format!("{package} {installed} is newer than the running kernel {release}.")
    } else {
        String::new()
    })))
}

fn aur_helper() -> Option<&'static str> {
    first_program(&["paru", "yay"])
}

async fn aur_available(ctx: &ProviderContext) -> bool {
    ctx.memo.get_or_try_init("provider:pacman:aur_available", || async {
        Ok(aur_helper().is_some() && pacman_present(ctx).await && !omarchy(ctx).await)
    }).await.is_ok_and(|available| *available)
}

fn is_vcs(name: &str) -> bool {
    ["-git", "-hg", "-svn", "-bzr", "-nightly", "-darcs", "-fossil", "-cvs"]
        .into_iter().any(|suffix| name.ends_with(suffix))
}

async fn aur_versions(ctx: &ProviderContext) -> Result<Arc<Updates>> {
    ctx.memo.get_or_try_init("provider:pacman:aur_versions", || async {
        let foreign = foreign_packages(ctx).await?;
        let names: Vec<_> = foreign.iter().filter(|name| !is_vcs(name)).cloned().collect();
        ctx.net.aur_rpc_info(&names).await
    }).await
}

async fn aur_review(ctx: &ProviderContext) -> bool {
    if let Ok(mode) = std::env::var("AIUP_AUR_MODE") {
        match mode.trim() {
            "review" => return true,
            "auto" | "trust" => return false,
            _ => {}
        }
    }
    ctx.memo
        .get_or_try_init("linux:aur_review_pref", || async {
            let path = ctx.paths.config_dir.join("preferences.json");
            let review = path.symlink_metadata().is_ok_and(|meta| meta.is_file() && meta.len() <= 1_048_576)
                && fs::File::open(path).ok().and_then(|file| {
                    serde_json::from_reader::<_, Value>(file.take(1_048_576)).ok()
                }).and_then(|data| data.get("aur").and_then(Value::as_str).map(|mode| mode == "review"))
                .unwrap_or(false);
            Ok(review)
        })
        .await
        .is_ok_and(|review| *review)
}

fn aur_step(ctx: &ProviderContext, helper: &str, operation: &[&str], name: Option<&str>, review: bool) -> Step {
    let mut args = operation.to_vec();
    if !review {
        if operation.first() == Some(&"-Rs") {
            args.push("--noconfirm");
        } else if helper == "paru" {
            args.extend(["--noconfirm", "--skipreview"]);
        } else {
            args.extend(["--noconfirm", "--answerdiff", "None", "--answerclean", "None", "--answeredit", "None"]);
        }
        if !ctx.interactive {
            args.extend(["--sudoflags", "-n"]);
        }
    }
    if let Some(name) = name {
        args.extend(["--", name]);
    }
    let mut step = step(helper, &args, Privilege::HelperSudo);
    step.needs_tty = ctx.interactive;
    step
}

// Debian and Ubuntu

fn read_debian_arch() -> String {
    if let Ok(archs) = fs::read_to_string("/var/lib/dpkg/arch") {
        if let Some(arch) = archs.split_whitespace().next() {
            return arch.to_owned();
        }
    }
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "x86" => "i386",
        "aarch64" => "arm64",
        "arm" if cfg!(target_abi = "eabihf") => "armhf",
        "arm" => "armel",
        "powerpc64" if cfg!(target_endian = "little") => "ppc64el",
        "powerpc64" => "ppc64",
        "riscv64" => "riscv64",
        other => other,
    }.to_owned()
}

async fn debian_arch(ctx: &ProviderContext) -> Arc<String> {
    ctx.memo.get_or_try_init("linux:debian_arch", || async { Ok(read_debian_arch()) })
        .await
        .unwrap_or_else(|_| Arc::new(read_debian_arch()))
}

fn debian_name(name: &str, arch: &str, native_arch: &str) -> String {
    if arch.is_empty() || arch == "all" || arch == native_arch || name.contains(':') {
        name.to_owned()
    } else {
        format!("{name}:{arch}")
    }
}

fn apt_stanza(text: &str) -> impl Iterator<Item = (&str, &str)> {
    text.lines().filter_map(|line| {
        if line.starts_with([' ', '\t']) {
            return None;
        }
        let (key, value) = line.split_once(':')?;
        Some((key, value.trim()))
    })
}

fn read_apt_db(native: String) -> Result<Packages> {
    let extended = read_optional(APT_EXTENDED_STATES)?;
    let auto: HashSet<_> = extended.split("\n\n").filter_map(|stanza| {
        let mut name = "";
        let mut arch = "";
        let mut auto = false;
        for (key, value) in apt_stanza(stanza) {
            match key {
                "Package" => name = value,
                "Architecture" => arch = value,
                "Auto-Installed" => auto = value == "1",
                _ => {}
            }
        }
        (auto && !name.is_empty()).then_some((name, arch))
    }).collect();

    let bytes = fs::read(DPKG_STATUS)?;
    let status = String::from_utf8_lossy(&bytes);
    let mut packages = Packages::new();
    for stanza in status.split("\n\n") {
        let mut name = "";
        let mut arch = "";
        let mut version = "";
        let mut description = "";
        let mut installed = false;
        for (key, value) in apt_stanza(stanza) {
            match key {
                "Package" => name = value,
                "Architecture" => arch = value,
                "Version" => version = value,
                "Description" => description = value,
                "Status" => {
                    // A held package can have "hold ok installed" and is still installed.
                    installed = value.split_whitespace().last() == Some("installed");
                }
                _ => {}
            }
        }
        if installed && !name.is_empty() && !version.is_empty() {
            let key = debian_name(name, arch, &native);
            let auto_arch = if arch == "all" { native.as_str() } else { arch };
            let explicit = !auto.contains(&(name, arch))
                && !auto.contains(&(name, auto_arch))
                && !auto.contains(&(name, ""));
            packages.insert(key.clone(), record("apt", &key, version, explicit, description));
        }
    }
    Ok(packages)
}

async fn apt_local(ctx: &ProviderContext) -> Result<Arc<Packages>> {
    ctx.memo.get_or_try_init("provider:apt:local_db", || async {
        let native = debian_arch(ctx).await.as_ref().clone();
        tokio::task::spawn_blocking(move || read_apt_db(native))
            .await
            .map_err(|err| AiupError::Other(format!("could not read dpkg status: {err}")))?
    }).await
}

fn apt_updates(output: &str, native: &str) -> Updates {
    let mut updates = Updates::new();
    for line in output.lines() {
        let Some((row, _)) = line.split_once("[upgradable from:") else {
            continue;
        };
        let mut words = row.split_whitespace();
        let (Some(label), Some(version), Some(arch)) = (words.next(), words.next(), words.next()) else {
            continue;
        };
        let Some((name, _)) = label.split_once('/') else {
            continue;
        };
        let name = debian_name(name, arch, native);
        if updates.get(&name).is_none_or(|old| dpkg_vercmp(version, old).is_gt()) {
            updates.insert(name, version.to_owned());
        }
    }
    updates
}

fn reboot(needed: bool, reason: impl Into<String>) -> RebootStatus {
    RebootStatus {
        needed,
        reason: reason.into(),
        ..RebootStatus::default()
    }
}

fn apt_reboot() -> Result<RebootStatus> {
    if !fs::exists("/var/run/reboot-required")? {
        return Ok(RebootStatus::default());
    }
    let listed = read_optional("/var/run/reboot-required.pkgs")?;
    let mut packages: Vec<_> = listed.split_whitespace().collect();
    packages.sort_unstable();
    packages.dedup();
    let reason = if packages.is_empty() {
        "A package requested a reboot.".to_owned()
    } else {
        format!("{} requested a reboot.", packages.join(", "))
    };
    Ok(reboot(true, reason))
}

// Fedora and openSUSE

fn dnf_program() -> Option<&'static str> {
    first_program(&["dnf5", "dnf"])
}

async fn rpm_packages(ctx: &ProviderContext, manager: &str) -> Result<Arc<Packages>> {
    let key = format!("provider:{manager}:inventory");
    ctx.memo.get_or_try_init(&key, || async {
        let (output_res, explicit) = tokio::join!(
            read_ok(ctx, "rpm", &[
                "-qa", "--qf", "%{NAME}\\t%{EPOCHNUM}\\t%{VERSION}\\t%{RELEASE}\\t%{ARCH}\\n",
            ]),
            async {
                if manager == "dnf" {
                    if let Some(dnf) = dnf_program() {
                        read_ok(ctx, dnf, &["-C", "repoquery", "--userinstalled", "--qf", "%{name}\\n"]).await
                            .map(|text| text.split_whitespace().map(str::to_owned).collect::<HashSet<_>>())
                            .unwrap_or_default()
                    } else {
                        HashSet::new()
                    }
                } else {
                    read_ok(ctx, "zypper", &[
                        "--non-interactive", "--no-refresh", "search", "--userinstalled", "--type", "package",
                    ]).await.map(|text| {
                        text.lines().filter_map(|line| {
                            let mut cols = line.split('|');
                            let status = cols.next()?.trim();
                            let name = cols.next()?.trim();
                            status.starts_with('i').then(|| name.to_owned())
                        }).collect()
                    }).unwrap_or_default()
                }
            }
        );
        let output = output_res?;

        let mut best: HashMap<&str, (&str, String)> = HashMap::new();
        let mut versions = HashMap::new();
        for line in output.lines() {
            let mut fields = line.split('\t');
            let (Some(name), Some(epoch), Some(version), Some(release), Some(arch)) =
                (fields.next(), fields.next(), fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            if matches!(name, "" | "gpg-pubkey" | "gpg-pubkey-release") || version.is_empty() {
                continue;
            }
            let mut evr = format!("{version}-{release}");
            if !matches!(epoch, "" | "0" | "(none)") {
                evr.insert_str(0, &format!("{epoch}:"));
            }
            let arch_rank = |arch: &str| match arch {
                arch if arch == std::env::consts::ARCH => 2,
                "noarch" => 1,
                _ => 0,
            };
            let prefer = best.get(name).is_none_or(|(old_arch, old_version)| {
                arch_rank(arch).cmp(&arch_rank(*old_arch))
                    .then_with(|| rpm_vercmp(&evr, old_version)).is_gt()
            });
            if prefer {
                best.insert(name, (arch, evr.clone()));
            }
            keep_rpm_update(&mut versions, &format!("{name}.{arch}"), &evr);
        }

        let mut packages = Packages::new();
        for (name, (arch, version)) in best {
            versions.remove(&format!("{name}.{arch}"));
            packages.insert(name.to_owned(), record(manager, name, &version, explicit.contains(name), ""));
        }
        for (name, version) in versions {
            let base = name.rsplit_once('.').map_or(name.as_str(), |(base, _)| base);
            packages.insert(name.clone(), record(manager, &name, &version, explicit.contains(base), ""));
        }
        Ok(packages)
    }).await
}

fn keep_rpm_update(updates: &mut Updates, name: &str, version: &str) {
    if !name.is_empty() && !version.is_empty()
        && updates.get(name).is_none_or(|old| rpm_vercmp(version, old).is_gt())
    {
        updates.insert(name.to_owned(), version.to_owned());
    }
}

fn dnf_updates(output: &str) -> Updates {
    let mut updates = Updates::new();
    let mut wrapped = None;
    for line in output.lines() {
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("obsoleting") || lower.starts_with("security:") {
            break;
        }
        if trimmed.is_empty() {
            wrapped = None;
            continue;
        }
        let mut fields = trimmed.split_whitespace();
        let (first, second, third, extra) = (fields.next(), fields.next(), fields.next(), fields.next());
        let row = match (first, second, third, extra) {
            (Some(package), Some(version), Some(_), None) => Some((package, version)),
            (Some(version), Some(_), None, None) if line.starts_with(char::is_whitespace) => {
                wrapped.take().map(|package| (package, version))
            }
            (Some(package), None, None, None) if package.contains('.') => {
                wrapped = Some(package);
                continue;
            }
            _ => None,
        };
        wrapped = None;
        let Some((package, version)) = row else {
            continue;
        };
        if let Some((name, arch)) = package.rsplit_once('.') {
            if !arch.is_empty() && arch.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                keep_rpm_update(&mut updates, name, version);
            }
        }
    }
    updates
}

fn zypper_updates(output: &str) -> Updates {
    let mut updates = Updates::new();
    for line in output.lines() {
        let mut cols = line.split('|').map(str::trim);
        let (Some(status), Some(_), Some(name), Some(_), Some(version)) =
            (cols.next(), cols.next(), cols.next(), cols.next(), cols.next())
        else {
            continue;
        };
        if status == "v" {
            keep_rpm_update(&mut updates, name, version);
        }
    }
    updates
}

fn service_units(output: &str) -> Vec<String> {
    let mut services: Vec<_> = output.lines().filter_map(|line| {
        let unit = line.trim();
        (unit.ends_with(".service") && !unit.contains(char::is_whitespace)).then(|| unit.to_owned())
    }).collect();
    services.sort_unstable();
    services.dedup();
    services
}

async fn dnf_reboot(ctx: &ProviderContext) -> Result<Option<RebootStatus>> {
    let dnf = required_program(dnf_program(), "dnf5 or dnf")?;
    let (reboot_res, services_res) = tokio::join!(
        read(ctx, dnf, &["-C", "needs-restarting", "-r"]),
        read_ok(ctx, dnf, &["-C", "needs-restarting", "-s"]),
    );
    let output = reboot_res?;
    let report = output.combined.to_ascii_lowercase();
    let needed = match output.exit_code {
        0 => false,
        1 if report.contains("reboot is required") || report.contains("reboot is recommended") => true,
        _ => return Ok(None),
    };
    let services = services_res.map(|output| service_units(&output)).unwrap_or_default();
    let reason = if needed { "DNF reports that core packages changed since boot." } else { "" };
    Ok(Some(RebootStatus { needed, reason: reason.to_owned(), services }))
}

async fn zypper_reboot(ctx: &ProviderContext) -> Result<Option<RebootStatus>> {
    let marker = Path::new("/run/reboot-needed").exists() || Path::new("/var/run/reboot-needed").exists();
    let needed = if marker {
        true
    } else {
        let output = read(ctx, "zypper", &["--non-interactive", "needs-rebooting"]).await?;
        match output.exit_code {
            102 => true,
            0 => false,
            _ => return Ok(None),
        }
    };
    let processes = read_ok(ctx, "zypper", &["--non-interactive", "ps", "-s"]).await;
    let services = processes.map(|output| {
        let mut units = Vec::new();
        let mut service_column = None;
        for line in output.lines() {
            let mut cols = line.split('|').map(str::trim);
            if let Some(column) = service_column {
                if let Some(unit) = cols.nth(column) {
                    if !unit.is_empty() && unit.bytes().any(|b| b.is_ascii_alphabetic())
                        && !unit.contains(char::is_whitespace)
                    {
                        units.push(unit.to_owned());
                    }
                }
            } else {
                service_column = cols.position(|col| col == "Service");
            }
        }
        units.sort_unstable();
        units.dedup();
        units
    }).unwrap_or_default();
    let reason = if needed { "Zypper reports that a package requested a reboot." } else { "" };
    Ok(Some(RebootStatus { needed, reason: reason.to_owned(), services }))
}

// Firmware

async fn firmware_installed(ctx: &ProviderContext) -> Result<Option<Installed>> {
    let Some(path) = which("fwupdmgr") else {
        return Ok(None);
    };
    let version = ctx.memo.get_or_try_init("provider:fwupd:version", || async {
        let output = read_ok(ctx, "fwupdmgr", &["--version"]).await?;
        Ok(extract_semver_like(&output).unwrap_or_default())
    }).await?;
    Ok(Some(Installed {
        version: version.as_ref().clone(),
        path: Some(path),
        channel: "fwupd".to_owned(),
        ..Installed::default()
    }))
}

async fn firmware_updates(ctx: &ProviderContext) -> Result<Updates> {
    let output = read(ctx, "fwupdmgr", &["get-updates", "--json"]).await?;
    if output.exit_code == 2 {
        return Ok(Updates::new());
    }
    let doc: Value = serde_json::from_str(&checked("fwupdmgr", output, &[0])?)?;
    let mut updates = Updates::new();
    if let Some(devices) = doc.get("Devices").and_then(Value::as_array) {
        for device in devices {
            let Some(id) = device.get("DeviceId").and_then(Value::as_str)
                .or_else(|| device.get("Name").and_then(Value::as_str))
            else {
                continue;
            };
            let version = device.get("Releases").and_then(Value::as_array)
                .and_then(|releases| releases.iter().find_map(|release| {
                    release.get("Version").and_then(Value::as_str).filter(|v| !v.is_empty())
                }));
            if let Some(version) = version {
                updates.insert(id.to_owned(), version.to_owned());
            }
        }
    }
    Ok(updates)
}

async fn firmware_reboot(ctx: &ProviderContext) -> Result<Option<RebootStatus>> {
    let (devices_res, history_res) = tokio::join!(
        read(ctx, "fwupdmgr", &["get-devices", "--json"]),
        read(ctx, "fwupdmgr", &["get-history", "--json"]),
    );
    let mut complete = true;
    for result in [devices_res, history_res] {
        let output = result?;
        if output.exit_code == 2 {
            continue;
        }
        let Some(doc) = (output.exit_code == 0)
            .then(|| serde_json::from_str::<Value>(&output.stdout).ok()).flatten()
        else {
            complete = false;
            continue;
        };
        if let Some(devices) = doc.get("Devices").and_then(Value::as_array) {
            if devices.iter().any(|device| {
                device.get("UpdateState").is_some_and(|state| {
                    matches!(state.as_u64(), Some(1 | 4))
                        || matches!(state.as_str(), Some("pending" | "needs-reboot"))
                })
            }) {
                return Ok(Some(reboot(true, "Firmware is waiting to apply at the next boot.")));
            }
        } else {
            complete = false;
        }
    }
    Ok(complete.then(RebootStatus::default))
}

// Flatpak and Snap

fn flatpak_ref(spec: &str) -> (&str, &str) {
    spec.split_once(':').unwrap_or(("flathub", spec))
}

fn flatpak_columns(line: &str) -> Option<(&str, &str, &str)> {
    let (id, version, name) = if line.contains('\t') {
        let mut fields = line.splitn(3, '\t').map(str::trim);
        (fields.next()?, fields.next().unwrap_or(""), fields.next().unwrap_or(""))
    } else {
        let line = line.trim();
        let (id, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let rest = rest.trim_start();
        let (version, name) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        (id, version, name.trim())
    };
    if !id.contains('.') || id.contains(char::is_whitespace) {
        return None;
    }
    Some((id, version, name))
}

fn flatpak_packages(output: &str) -> Packages {
    output.lines().filter_map(|line| {
        let (id, version, name) = flatpak_columns(line)?;
        Some((id.to_owned(), record("flatpak", id, version, true, name)))
    }).collect()
}

async fn flatpak_remotes(ctx: &ProviderContext, scope: &'static str) -> Result<Arc<HashSet<String>>> {
    let key = format!("provider:flatpak:remotes:{scope}");
    ctx.memo.get_or_try_init(&key, || async {
        let output = read_ok(ctx, "flatpak", &["remotes", scope, "--columns=name"]).await?;
        Ok(output.lines().map(str::trim).filter(|line| !line.is_empty()).map(str::to_owned).collect())
    }).await
}

async fn flatpak_remote_scope(ctx: &ProviderContext, remote: &str) -> Result<Option<&'static str>> {
    if remote.is_empty() || remote.starts_with('-') {
        return Err(AiupError::Usage("invalid Flatpak remote name".to_owned()));
    }
    let (user_res, system_res) = tokio::join!(
        flatpak_remotes(ctx, "--user"),
        flatpak_remotes(ctx, "--system"),
    );
    if user_res?.contains(remote) {
        return Ok(Some("--user"));
    }
    if system_res?.contains(remote) {
        return Ok(Some("--system"));
    }
    Ok(None)
}

fn snap_table(output: &str) -> impl Iterator<Item = Vec<&str>> {
    output.lines()
        .skip_while(|line| !line.trim_start().starts_with("Name "))
        .skip(1)
        .filter_map(|line| {
            let row: Vec<_> = line.split_whitespace().collect();
            (row.len() >= 4).then_some(row)
        })
}

fn snap_packages(output: &str) -> Packages {
    snap_table(output).filter_map(|row| {
        let notes = row.get(5).copied().unwrap_or("-");
        if notes.split(',').any(|note| note == "disabled") {
            return None;
        }
        let is_dependency = |name: &str| matches!(name, "base" | "core" | "snapd");
        let explicit = !is_dependency(row[0]) && !notes.split(',').any(is_dependency);
        Some((row[0].to_owned(), record("snap", row[0], row[1], explicit, "")))
    }).collect()
}

// Nix profiles

struct NixEntry {
    package: PackageRecord,
    selector: String,
    attr_path: String,
    flake: String,
}

struct NixProfile {
    modern: bool,
    entries: Vec<NixEntry>,
}

fn nix_package_version(name: &str) -> (&str, &str) {
    for (index, _) in name.match_indices('-') {
        let tail = &name[index + 1..];
        if tail.as_bytes().first().is_some_and(u8::is_ascii_digit) {
            return (&name[..index], tail);
        }
    }
    (name, "")
}

fn nix_store_package(path: &str) -> Option<(&str, &str)> {
    let (hash, package) = path.strip_prefix("/nix/store/")?.split_once('-')?;
    if hash.len() != 32 {
        return None;
    }
    let (name, version) = nix_package_version(package);
    let version = version.rsplit_once('-').map_or(version, |(head, tail)| {
        match tail {
            "bin" | "dev" | "devdoc" | "doc" | "info" | "lib" | "man" | "out" | "debug" | "static" => head,
            _ => version,
        }
    });
    Some((name, version))
}

fn nix_element(selector: &str, item: &Value) -> Option<NixEntry> {
    let attr_path = item.get("attrPath").and_then(Value::as_str).unwrap_or("");
    let flake = item.get("originalUrl").and_then(Value::as_str)
        .or_else(|| item.get("url").and_then(Value::as_str)).unwrap_or("");
    let store_path = item.get("storePaths").and_then(Value::as_array)
        .and_then(|paths| paths.iter().find_map(Value::as_str));
    let (store_name, version) = store_path.and_then(nix_store_package).unwrap_or(("", ""));
    let name = if !attr_path.is_empty() {
        attr_path.rsplit('.').next().unwrap_or(attr_path)
    } else if !store_name.is_empty() {
        store_name
    } else {
        selector
    };
    if name.is_empty() {
        return None;
    }
    let mut package = record("nix", name, version, true, "");
    package.path = store_path.map(PathBuf::from);
    Some(NixEntry { package, selector: selector.to_owned(), attr_path: attr_path.to_owned(), flake: flake.to_owned() })
}

fn parse_nix_profile(output: &str) -> Result<NixProfile> {
    let doc: Value = serde_json::from_str(output)?;
    let entries = match doc.get("elements") {
        Some(Value::Object(elements)) => elements.iter().filter_map(|(key, item)| nix_element(key, item)).collect(),
        Some(Value::Array(elements)) => elements.iter().enumerate()
            .filter_map(|(index, item)| nix_element(&index.to_string(), item)).collect(),
        _ => return Err(AiupError::Other("nix profile returned no elements list".to_owned())),
    };
    Ok(NixProfile { modern: true, entries })
}

async fn nix_profile(ctx: &ProviderContext) -> Result<Arc<NixProfile>> {
    ctx.memo.get_or_try_init("provider:nix:profile", || async {
        if which("nix").is_some() {
            let mut args = NIX_FEATURES.to_vec();
            args.extend(["profile", "list", "--json"]);
            match read_ok(ctx, "nix", &args).await {
                Ok(output) => return parse_nix_profile(&output),
                Err(err) if which("nix-env").is_none() => return Err(err),
                Err(_) => {}
            }
        }
        let output = read_ok(ctx, "nix-env", &["-q"]).await?;
        let entries = output.lines().filter_map(|line| {
            let selector = line.split_whitespace().next()?;
            let (name, version) = nix_package_version(selector);
            Some(NixEntry {
                package: record("nix", name, version, true, ""),
                selector: selector.to_owned(),
                attr_path: String::new(),
                flake: String::new(),
            })
        }).collect();
        Ok(NixProfile { modern: false, entries })
    }).await
}

fn nix_entry<'a>(profile: &'a NixProfile, target: &Target) -> Option<&'a NixEntry> {
    let (flake, attr) = spec(target).split_once('#').unwrap_or(("", spec(target)));
    profile.entries.iter().find(|entry| {
        let entry_flake = entry.flake.strip_prefix("flake:").unwrap_or(&entry.flake);
        (flake.is_empty() || flake.strip_prefix("flake:").unwrap_or(flake) == entry_flake)
            && (attr == entry.attr_path || attr == entry.package.name || attr == entry.selector)
    })
}

fn nix_ref(spec: &str) -> String {
    if spec.contains('#') { spec.to_owned() } else { format!("nixpkgs#{spec}") }
}

fn nix_step(args: &[&str]) -> Step {
    let mut full = NIX_FEATURES.to_vec();
    full.extend_from_slice(args);
    step("nix", &full, Privilege::None)
}

async fn nix_latest(ctx: &ProviderContext, target: &Target) -> Result<Option<String>> {
    let profile = nix_profile(ctx).await?;
    if !profile.modern {
        return Ok(None);
    }
    let reference = match nix_entry(&profile, target) {
        Some(entry) if !entry.flake.is_empty() && !entry.attr_path.is_empty() => {
            format!("{}#{}.version", entry.flake, entry.attr_path)
        }
        _ => format!("{}.version", nix_ref(spec(target))),
    };
    let key = format!("provider:nix:latest:{reference}");
    let version = ctx.memo.get_or_try_init(&key, || async {
        let mut args = NIX_FEATURES.to_vec();
        args.extend(["eval", "--raw", "--", &reference]);
        let output = read(ctx, "nix", &args).await?;
        let version = output.stdout.trim();
        Ok((output.exit_code == 0 && !version.is_empty() && !version.contains('\n'))
            .then(|| version.to_owned()))
    }).await?;
    Ok(version.as_ref().clone())
}

async fn nix_package_step(ctx: &ProviderContext, target: &Target, kind: &str) -> Result<Step> {
    let profile = nix_profile(ctx).await?;
    let selector = nix_entry(&profile, target).map_or(spec(target), |entry| entry.selector.as_str());
    if profile.modern {
        return Ok(match kind {
            "install" => nix_step(&["profile", "install", "--", &nix_ref(spec(target))]),
            "update" => nix_step(&["profile", "upgrade", "--", selector]),
            _ => nix_step(&["profile", "remove", "--", selector]),
        });
    }
    if spec(target).contains('#') {
        return Err(AiupError::PlatformUnsupported("the legacy Nix profile does not accept flake references".to_owned()));
    }
    Ok(match kind {
        "install" => step("nix-env", &["-iA", "--", &format!("nixpkgs.{}", spec(target))], Privilege::None),
        "update" => step("nix-env", &["-u", "--", selector], Privilege::None),
        _ => step("nix-env", &["-e", "--", selector], Privilege::None),
    })
}
