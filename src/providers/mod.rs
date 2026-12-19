//! Provider trait, shared read memoization cache, registry, and cross-provider helpers.
//!
//! Providers describe state and actions; the engine executes steps. Every provider is
//! object-safe (`dyn Provider`) via [`BoxFuture`] with zero proc-macro dependencies.

use std::any::Any;
use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, RwLock};

use tokio::sync::OnceCell;

use crate::config::Config;
use crate::error::{AiupError, Result};
use crate::model::{
    Action, ExecutionLane, Installed, Latest, PackageRecord, PlatformKind, Privilege,
    RebootStatus, Step, Target,
};
use crate::net::NetClient;
use crate::paths::Paths;
use crate::platform::{
    self,
    proc::{RunOutput, run_read},
};
use crate::versions;

pub mod agent_browser_chrome;
pub mod cua_driver;
pub mod lang_dev;
pub mod lang_js;
pub mod linux_system;
pub mod macos_brew;
pub mod macos_system;
pub mod vendor_recipe;
pub mod win_system;

/// Heap-allocated, `Send` future returned by object-safe [`Provider`] methods.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Canonical provider ownership precedence order across package managers and channels.
pub const OWNER_ORDER: &[&str] = &[
    "brew",
    "brew-cask",
    "pacman",
    "aur",
    "apt",
    "dnf",
    "zypper",
    "flatpak",
    "snap",
    "nix",
    "winget",
    "scoop",
    "choco",
    "appx",
    "mas",
    "mise",
    "uv",
    "pipx",
    "npm",
    "pnpm",
    "bun",
    "cargo",
    "rustup",
    "go",
    "gem",
    "vscode-ext",
    "screenpipe-dmg",
    "agent-browser-chrome",
    "vendor",
    "script",
    "recipe",
];

type ErasedEntry = Arc<dyn Any + Send + Sync>;
type MemoCell = Arc<OnceCell<ErasedEntry>>;

struct EmptyCellGuard<'a> {
    entries: &'a RwLock<HashMap<String, MemoCell>>,
    key: &'a str,
    cell: MemoCell,
}

impl Drop for EmptyCellGuard<'_> {
    fn drop(&mut self) {
        if self.cell.get().is_some() {
            return;
        }
        let mut guard = self.entries.write().unwrap_or_else(|err| err.into_inner());
        if guard
            .get(self.key)
            .is_some_and(|stored| Arc::ptr_eq(stored, &self.cell))
            && self.cell.get().is_none()
            && Arc::strong_count(&self.cell) == 2
        {
            guard.remove(self.key);
        }
    }
}

/// Thread-safe, type-erased memoization cache for read-only provider queries.
///
/// Providers namespace keys as `"provider:<name>:<query>"` so mutating steps can
/// invalidate all cached reads for a provider via [`ProviderContext::invalidate_provider`].
pub struct ReadMemo {
    entries: RwLock<HashMap<String, MemoCell>>,
}

impl Default for ReadMemo {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for ReadMemo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReadMemo").finish_non_exhaustive()
    }
}

impl ReadMemo {
    /// Creates an empty memoization cache.
    pub fn new() -> Self {
        Self {
            entries: RwLock::new(HashMap::new()),
        }
    }

    /// Returns a cached entry for `key` if present and matching type `T`.
    pub async fn get<T: Send + Sync + 'static>(&self, key: &str) -> Option<Arc<T>> {
        let entry = {
            let guard = self.entries.read().unwrap_or_else(|err| err.into_inner());
            guard.get(key).and_then(|cell| cell.get().cloned())
        }?;
        entry.downcast::<T>().ok()
    }

    /// Inserts `val` under `key`, replacing any prior value, and returns a shared handle.
    pub async fn insert<T: Send + Sync + 'static>(
        &self,
        key: impl Into<String>,
        val: T,
    ) -> Arc<T> {
        let arc = Arc::new(val);
        let erased: ErasedEntry = arc.clone();
        let cell = OnceCell::new();
        let _ = cell.set(erased);
        let mut guard = self.entries.write().unwrap_or_else(|err| err.into_inner());
        guard.insert(key.into(), Arc::new(cell));
        arc
    }

    /// Returns the cached entry for `key`, coalescing concurrent in-flight initializations
    /// per key without holding the map lock across `init`. Safe under invalidation and
    /// task cancellation: invalidation detaches any in-flight cell so stale writes cannot
    /// repopulate the cache, and cancelling a leader releases the slot for waiting callers.
    pub async fn get_or_try_init<T, F, Fut>(&self, key: &str, init: F) -> Result<Arc<T>>
    where
        T: Send + Sync + 'static,
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let mut init = Some(init);
        loop {
            let existing_cell = {
                let guard = self.entries.read().unwrap_or_else(|err| err.into_inner());
                if let Some(cell) = guard.get(key) {
                    if let Some(entry) = cell.get() {
                        if let Ok(typed) = entry.clone().downcast::<T>() {
                            return Ok(typed);
                        }
                        None
                    } else {
                        Some(Arc::clone(cell))
                    }
                } else {
                    None
                }
            };

            let cell = match existing_cell {
                Some(cell) => cell,
                None => {
                    let mut guard = self.entries.write().unwrap_or_else(|err| err.into_inner());
                    match guard.get(key) {
                        Some(cell) => {
                            if let Some(entry) = cell.get() {
                                if let Ok(typed) = entry.clone().downcast::<T>() {
                                    return Ok(typed);
                                }
                                let fresh = Arc::new(OnceCell::new());
                                guard.insert(key.to_owned(), Arc::clone(&fresh));
                                fresh
                            } else {
                                Arc::clone(cell)
                            }
                        }
                        None => {
                            let fresh = Arc::new(OnceCell::new());
                            guard.insert(key.to_owned(), Arc::clone(&fresh));
                            fresh
                        }
                    }
                }
            };

            let cleanup = EmptyCellGuard {
                entries: &self.entries,
                key,
                cell,
            };
            let init_slot = &mut init;
            let erased = cleanup
                .cell
                .get_or_try_init(move || async move {
                    let f = init_slot.take().ok_or_else(|| {
                        AiupError::Other(format!("memo initializer already consumed for {key}"))
                    })?;
                    let value = f().await?;
                    let erased: ErasedEntry = Arc::new(value);
                    Ok::<ErasedEntry, AiupError>(erased)
                })
                .await?
                .clone();

            if let Ok(typed) = erased.downcast::<T>() {
                return Ok(typed);
            }
            if init.is_none() {
                return Err(AiupError::Other(format!("memo type mismatch for {key}")));
            }
            drop(cleanup);
        }
    }

    /// Removes a single cached key.
    pub async fn invalidate(&self, key: &str) {
        let mut guard = self.entries.write().unwrap_or_else(|err| err.into_inner());
        guard.remove(key);
    }

    /// Removes every cached key starting with `prefix`.
    pub async fn invalidate_prefix(&self, prefix: &str) {
        let mut guard = self.entries.write().unwrap_or_else(|err| err.into_inner());
        guard.retain(|k, _| !k.starts_with(prefix));
    }

    /// Drops every cached entry.
    pub async fn clear(&self) {
        let mut guard = self.entries.write().unwrap_or_else(|err| err.into_inner());
        guard.clear();
    }
}

/// Shared execution context passed to every provider method.
#[derive(Clone)]
pub struct ProviderContext {
    pub config: Arc<Config>,
    pub paths: Arc<Paths>,
    pub net: NetClient,
    pub platform: PlatformKind,
    pub interactive: bool,
    pub no_sudo: bool,
    pub dry_run: bool,
    pub force: bool,
    pub refresh: bool,
    pub fleet_coordinator: bool,
    pub memo: Arc<ReadMemo>,
}

impl ProviderContext {
    /// Returns `true` when running inside an SSH session.
    pub fn is_ssh(&self) -> bool {
        platform::is_ssh_session()
    }

    /// Invalidates all memoized reads for `provider_name` (and also `pacman` when
    /// `provider_name` is `"aur"` because AUR installs mutate the local pacman database).
    pub fn invalidate_provider(&self, provider_name: &str) -> BoxFuture<'_, ()> {
        let prefix = format!("provider:{provider_name}:");
        let also_pacman = provider_name == "aur";
        let vendor_pair = matches!(provider_name, "script" | "vendor");
        Box::pin(async move {
            self.memo.invalidate_prefix(&prefix).await;
            if vendor_pair {
                let peer = if prefix == "provider:vendor:" { "script" } else { "vendor" };
                self.memo.invalidate_prefix(&format!("provider:{peer}:installed:")).await;
            }
            if also_pacman {
                self.memo.invalidate_prefix("provider:pacman:").await;
            }
        })
    }
}

/// Object-safe async interface implemented by every package manager / channel provider.
pub trait Provider: Send + Sync {
    /// Stable channel name (e.g. `"brew"`, `"pacman"`, `"npm"`, `"winget"`).
    fn name(&self) -> &'static str;

    /// Returns `true` when this provider's underlying manager is usable on this host.
    fn is_available<'a>(&'a self, ctx: &'a ProviderContext) -> BoxFuture<'a, bool>;

    /// Returns installation metadata for `target`, or `Ok(None)` when not installed.
    fn installed<'a>(
        &'a self,
        ctx: &'a ProviderContext,
        target: &'a Target,
    ) -> BoxFuture<'a, Result<Option<Installed>>>;

    /// Queries the latest version available for `target`.
    fn latest<'a>(
        &'a self,
        _ctx: &'a ProviderContext,
        _target: &'a Target,
    ) -> BoxFuture<'a, Result<Option<Latest>>> {
        Box::pin(async { Ok(None) })
    }

    /// Returns a bulk map of outdated package names to their available version strings.
    fn outdated<'a>(
        &'a self,
        _ctx: &'a ProviderContext,
    ) -> BoxFuture<'a, Result<HashMap<String, String>>> {
        Box::pin(async { Ok(HashMap::new()) })
    }

    /// Lists packages installed through this provider that may be updated outside the catalog.
    fn extras<'a>(
        &'a self,
        _ctx: &'a ProviderContext,
    ) -> BoxFuture<'a, Result<Vec<PackageRecord>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// Builds an [`Action`] that installs `target`.
    fn install<'a>(
        &'a self,
        _ctx: &'a ProviderContext,
        target: &'a Target,
    ) -> BoxFuture<'a, Result<Action>> {
        let provider = self.name();
        let spec = if target.spec.is_empty() {
            target.id.clone()
        } else {
            target.spec.clone()
        };
        Box::pin(async move {
            Err(AiupError::PlatformUnsupported(format!(
                "provider `{provider}` does not support installing `{spec}`"
            )))
        })
    }

    /// Builds an [`Action`] that updates `target`.
    fn update<'a>(
        &'a self,
        _ctx: &'a ProviderContext,
        target: &'a Target,
    ) -> BoxFuture<'a, Result<Action>> {
        let provider = self.name();
        let spec = if target.spec.is_empty() {
            target.id.clone()
        } else {
            target.spec.clone()
        };
        Box::pin(async move {
            Err(AiupError::PlatformUnsupported(format!(
                "provider `{provider}` does not support updating `{spec}`"
            )))
        })
    }

    /// Builds an [`Action`] that removes `target`.
    fn remove<'a>(
        &'a self,
        _ctx: &'a ProviderContext,
        target: &'a Target,
    ) -> BoxFuture<'a, Result<Action>> {
        let provider = self.name();
        let spec = if target.spec.is_empty() {
            target.id.clone()
        } else {
            target.spec.clone()
        };
        Box::pin(async move {
            Err(AiupError::PlatformUnsupported(format!(
                "provider `{provider}` does not support removing `{spec}`"
            )))
        })
    }

    /// Builds a whole-system upgrade [`Action`], if this provider supports `aiup system`.
    fn system_upgrade<'a>(
        &'a self,
        _ctx: &'a ProviderContext,
    ) -> BoxFuture<'a, Result<Option<Action>>> {
        Box::pin(async { Ok(None) })
    }

    /// Reports whether the host requires a reboot after system updates.
    fn reboot_status<'a>(
        &'a self,
        _ctx: &'a ProviderContext,
    ) -> BoxFuture<'a, Result<Option<RebootStatus>>> {
        Box::pin(async { Ok(None) })
    }

    /// Optional hook to warm bulk read caches before checking a batch of `targets`.
    fn prefetch<'a>(
        &'a self,
        _ctx: &'a ProviderContext,
        _targets: &'a [Target],
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }
}

fn matches_tailscale_token(raw: &str) -> bool {
    let normalized = raw.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return false;
    }
    matches!(
        normalized.as_str(),
        "tailscale"
            | "tailscale-app"
            | "tailscale.tailscale"
            | "bc:tailscale"
            | "bc:tailscale-app"
            | "bf:tailscale"
            | "pkg:pacman:tailscale"
            | "pkg:apt:tailscale"
            | "pkg:dnf:tailscale"
            | "pkg:zypper:tailscale"
            | "pkg:brew:tailscale"
            | "pkg:brew-cask:tailscale"
            | "pkg:brew-cask:tailscale-app"
            | "pkg:winget:tailscale.tailscale"
            | "pkg:scoop:tailscale"
            | "pkg:choco:tailscale"
    )
}

/// Returns `true` when `id` or `spec` refers to Tailscale so transport-dependent updates
/// are ordered last (or deferred on a fleet coordinator).
pub fn is_transport_last(id: &str, spec: &str) -> bool {
    matches_tailscale_token(id) || matches_tailscale_token(spec)
}

/// Constructs an [`Action`] with no steps (for skipped, deferred, self-updated, or failed outcomes).
pub fn empty_action(
    target: &Target,
    kind: &str,
    note: impl Into<String>,
    result: Option<&str>,
) -> Action {
    Action {
        target: target.clone(),
        kind: kind.to_owned(),
        steps: Vec::new(),
        note: note.into(),
        result: result.unwrap_or("").to_owned(),
        system_covered: false,
        lane: ExecutionLane::default(),
    }
}

/// Constructs an [`Action`] containing a single [`Step`] on the given [`ExecutionLane`].
pub fn single_step_action(
    target: &Target,
    kind: &str,
    step: Step,
    lane: ExecutionLane,
) -> Action {
    Action {
        target: target.clone(),
        kind: kind.to_owned(),
        steps: vec![step],
        note: String::new(),
        result: String::new(),
        system_covered: false,
        lane,
    }
}

/// Constructs a [`Step`] with standard defaults for optional environment, cwd, and exit codes.
pub fn make_step(
    program: impl Into<String>,
    args: Vec<String>,
    privilege: Privilege,
    timeout_secs: u64,
    description: impl Into<String>,
) -> Step {
    Step {
        program: program.into(),
        args,
        privilege,
        timeout_secs: Some(timeout_secs),
        description: description.into(),
        ..Step::default()
    }
}

/// Formats a bulk item count with singular/plural labels (e.g. `"1 extension"`, `"4 tools"`).
pub fn format_bulk_count(count: u32, singular: &str, plural: &str) -> String {
    if count == 1 {
        format!("{count} {singular}")
    } else {
        format!("{count} {plural}")
    }
}

/// Runs a read-only version command via [`run_read`] and extracts a semver-like version string.
pub async fn probe_command_version(cmd: &str, args: &[&str], timeout_secs: u64) -> Option<String> {
    let output: RunOutput = run_read(cmd, args, timeout_secs, 64 * 1024).await.ok()?;
    if output.exit_code != 0 {
        return None;
    }
    versions::extract_semver_like(&output.stdout)
        .or_else(|| versions::extract_semver_like(&output.stderr))
}

/// Ordered registry of active [`Provider`] instances indexed by channel name.
pub struct ProviderRegistry {
    providers: Vec<Arc<dyn Provider>>,
    by_name: HashMap<&'static str, usize>,
}

impl Default for ProviderRegistry {
    fn default() -> Self {
        Self::empty()
    }
}

impl fmt::Debug for ProviderRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&'static str> = self.providers.iter().map(|p| p.name()).collect();
        f.debug_struct("ProviderRegistry")
            .field("providers", &names)
            .finish()
    }
}

impl ProviderRegistry {
    /// Creates an empty provider registry.
    pub fn empty() -> Self {
        Self {
            providers: Vec::new(),
            by_name: HashMap::new(),
        }
    }

    /// Registers a provider, replacing any existing entry with the same name.
    pub fn register(&mut self, provider: Arc<dyn Provider>) {
        let name = provider.name();
        if let Some(&idx) = self.by_name.get(name) {
            self.providers[idx] = provider;
        } else {
            let idx = self.providers.len();
            self.providers.push(provider);
            self.by_name.insert(name, idx);
        }
    }

    /// Registers every provider from an iterator in order.
    pub fn register_all(&mut self, providers: impl IntoIterator<Item = Arc<dyn Provider>>) {
        for provider in providers {
            self.register(provider);
        }
    }

    /// Looks up a provider by channel name.
    pub fn get(&self, name: &str) -> Option<Arc<dyn Provider>> {
        let &idx = self.by_name.get(name)?;
        self.providers.get(idx).cloned()
    }

    /// Returns all registered providers in registration order.
    pub fn all(&self) -> &[Arc<dyn Provider>] {
        &self.providers
    }

    /// Builds the full provider registry for `platform`.
    pub fn for_platform(platform: PlatformKind) -> Self {
        let mut registry = Self::empty();
        match platform {
            PlatformKind::MacOs => {
                registry.register_all(macos_brew::providers());
                registry.register_all(macos_system::providers());
            }
            PlatformKind::Linux => {
                registry.register_all(linux_system::providers());
                registry.register_all(macos_brew::linuxbrew_providers());
            }
            PlatformKind::Windows => {
                registry.register_all(win_system::providers());
            }
        }
        registry.register_all(lang_js::providers());
        registry.register_all(lang_dev::providers());
        registry.register_all(vendor_recipe::providers());
        registry.register_all(agent_browser_chrome::providers());
        registry
    }
}
