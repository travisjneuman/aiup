"""What a run will do for each tool, before anything changes (design doc 6.5, 7.3, 9.1).

For each requested tool: preferences (exclusions, holds), the channel
resolution, the installed copy, the latest version (with the self-updated
rule: a copy at or past what its channel offers is never touched, so it is
never downgraded) and the provider's action. Reads run in parallel; nothing
here changes a tool.

Package ids (``pkg:<manager>:<name>``) are packages you installed with a
user-level package manager that no catalog tool covers. A plain run updates
them like Homebrew extras on macOS (``update_installed_brew_extra``), on the
package lanes ``aiup settings extras`` turns on (design section 6.8):
``auto`` updates them, ``report`` lists their updates only, ``off`` leaves
the manager alone. Full system upgrades cover their own packages.

One owner per command (section 8.4): a package the catalog covers, or whose
command another lane owns first, is never queued. When a manager can update
several packages in one command (``uv tool upgrade``, ``pipx upgrade-all``,
``rustup update``, ``mise upgrade``), the plan turns its package jobs into one
bulk job, ``pkg:<manager>:*``, with one result row.

Item sources: :data:`EXTRA_SOURCES` lists where a plain run's ids come from
after the catalog, and :data:`ID_RESOLVERS` how a job for such an id is
resolved. A new kind of item adds one of each. User recipes (``usr:<ID>``,
catalog/recipes.py) use both, plus :data:`ID_PREPARERS`, which runs on the
main thread before the parallel reads, so a new or changed recipe can be
asked about in the terminal before anything of it runs.
"""

from __future__ import annotations

from dataclasses import dataclass, field
import os
from pathlib import Path
from typing import TYPE_CHECKING, Callable, Dict, List, Mapping, Optional, Sequence, Set, Tuple

from aiup.model import EMPTY_RESULTS, PENDING_UPDATE_NOTE, Action, CatalogEntry, Installed, Latest, PackageRecord, Target

from aiup.engine import host
from aiup.engine.channels import Copy, Resolution, channel_label, find_copies, hook_for, resolve
from aiup.engine.latest import classify, prefetch_outdated, read_latest, self_updated_note
from aiup.engine.prefs import ChannelChoices, Preferences, extras_lanes, policy_reason

if TYPE_CHECKING:
    from aiup.catalog.loader import Catalog
    from aiup.catalog.recipes import Recipe
    from aiup.engine.context import Context
    from aiup.providers.base import Provider

INFRA_CATEGORY = "infra"
PACKAGES_CATEGORY = "packages"
PACKAGE_PREFIX = "pkg:"
RECIPE_PREFIX = "usr:"
OS_LABELS = {"linux": "Linux", "windows": "Windows", "darwin": "macOS"}
# Packages another updater owns (macOS: node belongs to the npm updater, not a Homebrew extra).
EXTRAS_SKIP: Mapping[str, Tuple[str, ...]] = {"brew": ("node",)}
# The package part of a bulk job id: pkg:<manager>:* (providers.base.BULK_PACKAGE).
BULK_NAME = "*"
# Transport-critical tools that may restart networking or VPN tunnels; run last so SSH sessions finish first.
LAST_TOOLS = frozenset({"tailscale"})


def _defer_tailscale_from_system(ctx: "Context") -> bool:
    """True when Tailscale must stay out of bulk Windows system upgrades (SSH or fleet coordinator)."""
    env = getattr(ctx, "env", None)
    mapping = env if isinstance(env, Mapping) else os.environ
    return bool(
        mapping.get("SSH_CONNECTION")
        or mapping.get("SSH_CLIENT")
        or mapping.get("AIUP_FLEET_COORDINATOR") == "1"
    )


def _bulk_count_label(count: int, label: str) -> str:
    """Format a bulk count with singular/plural grammar (``1 tool``, ``4 tools``)."""
    if count == 1 and label.endswith("s") and not label.endswith("ss"):
        label = label[:-1]
    return "{} {}".format(count, label)


@dataclass
class Job:
    """One tool in a run."""

    tool: str
    op: str                                   # install | update
    explicit: bool
    entry: Optional[CatalogEntry] = None
    resolution: Optional[Resolution] = None
    target: Optional[Target] = None
    provider: Optional["Provider"] = None
    installed: Optional[Installed] = None     # copy on the active channel at plan time
    latest: Optional[Latest] = None
    status: str = "run"                       # run | skipped | current | self-updated | deferred | failed
    note: str = ""
    before: str = "not installed"
    action: Optional[Action] = None
    retire: Tuple[Copy, ...] = ()
    notes: List[str] = field(default_factory=list)
    system_manager: str = ""                   # row id of the full system upgrade that covers this tool

    @property
    def package(self) -> bool:
        """True for a ``pkg:<manager>:<name>`` job (a package outside the catalog)."""
        return self.tool.startswith(PACKAGE_PREFIX)

    @property
    def category(self) -> str:
        """The catalog category, ``packages`` for a package job, "" when unknown."""
        if self.entry is not None:
            return self.entry.category
        return PACKAGES_CATEGORY if self.package else ""

    @property
    def channel(self) -> str:
        """The active channel ("" when none)."""
        return self.target.channel if self.target is not None else ""

    @property
    def lane(self) -> str:
        """The provider's lane; "main" for exclusive providers and when unknown."""
        if self.provider is None or self.provider.exclusive:
            return "main"
        return self.provider.lane or "main"

    def stop(self, status: str, note: str) -> None:
        """Mark the job as not running, with a reason."""
        self.status = status
        self.note = note


def order_tools(catalog: "Catalog", tools: Sequence[str]) -> List[str]:
    """Infrastructure first (macOS ``main_update``), then package ids, recipes, transport-critical tools last."""
    unique = list(dict.fromkeys(tools))
    def rank(tool: str) -> int:
        if tool in LAST_TOOLS:
            return 4
        if tool.startswith(RECIPE_PREFIX):
            return 3
        if tool.startswith(PACKAGE_PREFIX):
            return 2
        entry = catalog.get(tool)
        return 0 if entry is not None and entry.category == INFRA_CATEGORY else 1
    return sorted(unique, key=rank)


def plan_jobs(ctx: "Context", catalog: "Catalog", tools: Sequence[str], op: str, explicit: bool,
              prefs: Preferences, choices: ChannelChoices, installed_only: bool = False,
              system_coverage: Optional[Mapping[str, str]] = None) -> List[Job]:
    """Plan every tool. ``op`` is "update" or "install".

    ``installed_only`` drops tools with no copy here instead of listing them
    as skipped (a plain run, macOS ``installed_update_tools``); the installed
    read is the same one the plan uses, so nothing is read twice.
    """
    jobs = resolve_jobs(ctx, catalog, tools, op, explicit, prefs, choices, installed_only)
    hold_shared_runtimes(ctx, jobs)
    if system_coverage:
        defer_windows_tailscale = ctx.os_name == "windows" and _defer_tailscale_from_system(ctx)
        for job in jobs:
            if job.status == "run" and job.op == "update" and job.installed is not None:
                if defer_windows_tailscale and job.tool in LAST_TOOLS and job.channel == "winget":
                    continue
                job.system_manager = system_coverage.get(job.channel, "")
    providers = {job.provider.name: job.provider for job in jobs
                 if job.status == "run" and job.provider is not None and job.op == "update"
                 and not job.system_manager}
    prefetch_outdated(ctx, providers.values())
    _parallel(ctx, jobs, lambda job: _finish(ctx, job))
    return group_bulk(ctx, jobs)


def resolve_jobs(ctx: "Context", catalog: "Catalog", tools: Sequence[str], op: str, explicit: bool,
                 prefs: Preferences, choices: ChannelChoices, installed_only: bool = False) -> List[Job]:
    """Preferences, channel resolution and the installed copy, without latest versions or actions.

    ``aiup check`` stops here; :func:`plan_jobs` goes on to plan the actions.
    """
    wanted = expand_bulk_ids(ctx, catalog, tools)
    for prepare in ID_PREPARERS:
        prepare(ctx, wanted, prefs)
    jobs = [Job(tool=t, op=op, explicit=explicit, entry=catalog.get(t)) for t in order_tools(catalog, wanted)]
    _parallel(ctx, jobs, lambda job: _resolve(ctx, job, prefs, choices, installed_only))
    if installed_only:
        jobs = [job for job in jobs if job.status != ABSENT]
    return jobs


ABSENT = "absent"   # installed_only: not here, so not part of the run


def installed_ids(ctx: "Context", catalog: "Catalog") -> List[str]:
    """Every catalog id offered here, then the ids from :data:`EXTRA_SOURCES`.

    Pass the result to :func:`plan_jobs` with ``installed_only=True``.
    """
    ids = [entry.id for entry in catalog.available_on(ctx.os_name)]
    for source in EXTRA_SOURCES:
        ids.extend(source(ctx, catalog))
    return list(dict.fromkeys(ids))


def lane_managers(ctx: "Context") -> Tuple[str, ...]:
    """Package lanes that are not off here, in run order (``aiup settings extras``)."""
    return tuple(m for m in extras_lanes(ctx.os_name) if ctx.settings.extras_mode(ctx.os_name, m) != "off")


def extras_ids(ctx: "Context", catalog: "Catalog") -> List[str]:
    """``pkg:<manager>:<name>`` for the packages a plain run looks at, lane by lane.

    Only packages installed on request at user scope. Packages a catalog
    tool covers (macOS ``catalog_covers_brew``), packages another updater
    owns, and packages whose command another lane owns first are left out.
    A bulk-only lane (VS Code extensions, firmware) gives one ``pkg:M:*``.
    """
    out: List[str] = []
    for manager, provider, records in lane_records(ctx, catalog):
        if provider.bulk_only:
            out.append(bulk_id(manager))
            continue
        out.extend(PACKAGE_PREFIX + manager + ":" + record.name for record in records)
    return list(dict.fromkeys(out))


def recipe_ids(ctx: "Context", catalog: "Catalog") -> List[str]:
    """``usr:<ID>`` for each recipe for this system whose ``present`` path exists.

    Only with ``aiup settings recipes on``; otherwise the file is not read. A
    refused file or recipe is reported once on stderr and left out.
    """
    from aiup.catalog import recipes

    if not recipes.enabled(ctx):
        return []
    recipes.report_problems(ctx)
    loaded = recipes.current(ctx)
    return [recipe.item_id for recipe in loaded.recipes
            if recipe.here and not recipe.error and os.path.exists(recipe.present)]


# Where a plain run's ids come from after the catalog, in order. Each source
# returns ids in run order.
EXTRA_SOURCES: List[Callable[["Context", "Catalog"], List[str]]] = [extras_ids, recipe_ids]


def bulk_id(manager: str) -> str:
    """The id of one manager's bulk job."""
    return PACKAGE_PREFIX + manager + ":" + BULK_NAME


def lane_records(ctx: "Context", catalog: "Catalog") -> List[Tuple[str, "Provider", List[PackageRecord]]]:
    """(manager, provider, records a plain run may update) for each lane that is not off."""
    lanes: List[Tuple[str, "Provider", List[PackageRecord]]] = []
    for manager in lane_managers(ctx):
        provider = ctx.provider(manager) if ctx.provider_available(manager) else None
        if provider is None:
            continue
        if provider.bulk_only:
            lanes.append((manager, provider, []))
            continue
        try:
            records = list(provider.extras(ctx) or ())
        except (OSError, ValueError, NotImplementedError):
            continue
        covered = _covered(ctx, catalog, manager)
        skip = EXTRAS_SKIP.get(manager, ())
        kept = [r for r in records
                if r.name and r.explicit and r.scope == "user" and r.name not in skip
                and _key(manager, r.name) not in covered]
        lanes.append((manager, provider, list({r.name: r for r in kept}.values())))
    return _one_owner(ctx, lanes)


def _one_owner(ctx: "Context", lanes: List[Tuple[str, "Provider", List[PackageRecord]]]
               ) -> List[Tuple[str, "Provider", List[PackageRecord]]]:
    """Drop packages whose command the catalog or an earlier owner claims (owners.OWNER_ORDER)."""
    from aiup.detect import owners

    claims = [owners.Claim(manager, r.name, owners.package_commands(ctx, manager, r.name, r.paths), tuple(r.paths))
              for manager, _, records in lanes for r in records]
    claims = [c for c in claims if c.commands]
    if not claims:
        return lanes
    losers = owners.resolve_claims(ctx, claims).losers
    if not losers:
        return lanes
    return [(manager, provider, [r for r in records if (manager, r.name) not in losers])
            for manager, provider, records in lanes]


# A version manager whose runtimes other lanes install into (Node, Ruby, Python under mise).
RUNTIME_MANAGER = "mise"
_VENV_MAX = 64 * 1024


def shared_note(name: str) -> str:
    """The note of a mise tool a plain run leaves out of ``mise upgrade``."""
    return "Update with aiup only pkg:{0}:{1} (other packages use this {1}).".format(RUNTIME_MANAGER, name)


def hold_shared_runtimes(ctx: "Context", jobs: Sequence[Job]) -> None:
    """In a plain run, leave out a mise tool whose install folder other lanes' packages use.

    Upgrading Node, Ruby or Python under mise can strand the npm globals,
    gems or Python tool environments built on it, so such a tool is updated
    only when it is named (``aiup only pkg:mise:NAME``).
    """
    from aiup.detect import files

    held = [job for job in jobs if job.package and not job.explicit and job.status == "run" and job.op == "update"
            and job.channel == RUNTIME_MANAGER and job.target is not None and job.target.package != BULK_NAME
            and job.installed is not None and job.installed.path]
    if not held:
        return
    used = _other_lane_paths(ctx)
    if not used:
        return
    for job in held:
        root = files.real(job.installed.path or "") if job.installed is not None else ""
        if root and any(files.inside(path, root) for path in used):
            job.stop("skipped", shared_note(job.target.package if job.target is not None else job.tool))


def _other_lane_paths(ctx: "Context") -> List[str]:
    """Real paths of the packages the other lanes that are not off hold, with each venv's Python home."""
    from aiup.detect import files
    from aiup.engine.cache import read_text_bounded

    out: List[str] = []
    for manager in lane_managers(ctx):
        if manager == RUNTIME_MANAGER:
            continue
        provider = ctx.provider(manager) if ctx.provider_available(manager) else None
        if provider is None or provider.bulk_only:
            continue
        try:
            records = list(provider.extras(ctx) or ())
        except (OSError, ValueError, NotImplementedError):
            continue
        for record in records:
            for path in record.paths:
                if not path:
                    continue
                real = files.real(path)
                out.append(real)
                # A Python tool's command sits in <venv>/bin; the venv names the Python it was built on.
                for folder in (real, os.path.dirname(real), os.path.dirname(os.path.dirname(real))):
                    if not files.exists_dir(folder):
                        continue
                    text = read_text_bounded(Path(folder) / "pyvenv.cfg", _VENV_MAX)
                    for line in (text or "").splitlines():
                        key, _, value = line.partition("=")
                        if key.strip().lower() == "home" and value.strip():
                            out.append(files.real(value.strip()))
    return list(dict.fromkeys(out))


def expand_bulk_ids(ctx: "Context", catalog: "Catalog", tools: Sequence[str]) -> List[str]:
    """``pkg:M:*`` for a manager with per-package jobs becomes that lane's package ids.

    A resumed or retried bulk job is planned again from the packages, so it
    runs only what is still out of date. Bulk-only lanes keep their one id.
    """
    if not any(t.startswith(PACKAGE_PREFIX) and t.endswith(":" + BULK_NAME) for t in tools):
        return list(tools)
    lanes = {manager: (provider, records) for manager, provider, records in lane_records(ctx, catalog)}
    out: List[str] = []
    for tool in tools:
        _, manager, name = (tool.split(":", 2) + ["", ""])[:3]
        lane = lanes.get(manager) if tool.startswith(PACKAGE_PREFIX) and name == BULK_NAME else None
        if lane is None or lane[0].bulk_only:
            out.append(tool)
            continue
        out.extend(PACKAGE_PREFIX + manager + ":" + record.name for record in lane[1])
    return list(dict.fromkeys(out))


def _covered(ctx: "Context", catalog: "Catalog", manager: str) -> Set[str]:
    """Package names a catalog tool installs through ``manager``, compared with :func:`_key`."""
    found: Set[str] = set()
    for entry in catalog.available_on(ctx.os_name):
        for target in entry.targets_for(ctx.os_name):
            if target.channel == manager and target.package:
                found.add(_key(manager, target.package))
    return found


def _key(manager: str, package: str) -> str:
    """A package name for comparing (``owners.package_key``): ``markitdown[all]`` matches ``markitdown``."""
    from aiup.detect.owners import package_key

    return package_key(manager, package)


def _parallel(ctx: "Context", jobs: List[Job], work: Callable[[Job], None]) -> None:
    todo = [job for job in jobs if job.status == "run"]
    if not todo:
        return
    workers = max(1, min(len(todo), ctx.config.check_workers))

    def guarded(job: Job) -> None:
        try:
            work(job)
        except Exception as exc:  # noqa: BLE001  one provider bug must not stop the others
            job.stop("failed", "Could not plan " + job.tool + ": " + type(exc).__name__ + ".")

    host.map_threads(workers, guarded, todo)


def _resolve(ctx: "Context", job: Job, prefs: Preferences, choices: ChannelChoices,
             installed_only: bool = False) -> None:
    entry = job.entry
    if entry is None:
        for prefix, resolver in ID_RESOLVERS.items():
            if job.tool.startswith(prefix):
                resolver(ctx, job, prefs, installed_only)
                return
        job.stop("failed", "Unknown tool: " + job.tool)
        return
    copies: Optional[Tuple[Copy, ...]] = None
    if installed_only:
        if not entry.available_on(ctx.os_name):
            job.stop(ABSENT, "")
            return
        copies = find_copies(entry, ctx)
        if not copies:
            job.stop(ABSENT, "")
            return
    if job.op == "update":
        reason = policy_reason(prefs, job.tool)
        if reason:
            job.stop("skipped", reason)
            return
    if not entry.available_on(ctx.os_name):
        job.stop("skipped" if job.op == "update" else "failed",
                 "No {} install channel for {} yet.".format(OS_LABELS.get(ctx.os_name, ctx.os_name), job.tool))
        return
    res = resolve(entry, ctx.os_name, choices.policy, choices.picks, ctx, copies)
    job.resolution = res
    if res.active is None:
        job.stop("skipped" if job.op == "update" and not job.explicit else "failed", res.reason)
        return
    job.target = res.active
    job.provider = ctx.provider(res.active.channel)
    if job.provider is None:
        job.stop("failed", channel_label(res.active.channel) + " is not available on this computer.")
        return
    job.installed = res.copy_on(res.active.channel)
    first = res.installed[0][1] if res.installed else None
    shown = job.installed or first
    job.before = (shown.version or "unknown") if shown is not None else "not installed"
    _choose_op(job, res)


def _resolve_package(ctx: "Context", job: Job, prefs: Preferences, installed_only: bool) -> None:
    """A ``pkg:<manager>:<name>`` job: updates only, on this OS's package lanes that are not off."""
    _, manager, name = (job.tool.split(":", 2) + ["", ""])[:3]
    lanes = extras_lanes(ctx.os_name)
    if job.op != "update" or manager not in lanes or not name:
        job.stop(ABSENT if installed_only else "skipped",
                 "Named package updates are available for these lanes: {}.".format(
                     ", ".join(channel_label(m) for m in lanes) or "no manager"))
        return
    if ctx.settings.extras_mode(ctx.os_name, manager) == "off":
        job.stop(ABSENT if installed_only else "skipped",
                 "aiup leaves {0} alone: aiup settings extras {0} is off. "
                 "Turn it on with: aiup settings extras {0} auto".format(manager))
        return
    target = Target(channel=manager, package=name)
    provider = ctx.provider(manager) if ctx.provider_available(manager) else None
    installed: Optional[Installed] = None
    if provider is not None:
        try:
            installed = provider.installed(ctx, target)
        except (OSError, ValueError, NotImplementedError):
            installed = None
    if installed is None:
        if installed_only:
            job.stop(ABSENT, "")
        else:
            job.stop("skipped", "No longer installed through " + channel_label(manager) + ".")
        return
    reason = policy_reason(prefs, job.tool)
    if reason:
        job.stop("skipped", reason)
        return
    job.target, job.provider, job.installed = target, provider, installed
    job.before = installed.version or "unknown"


def _recipe_for(ctx: "Context", tool: str) -> Optional["Recipe"]:
    """The recipe for ``usr:<ID>`` when it is on, loaded, for this system, valid and present."""
    from aiup.catalog import recipes

    if not recipes.enabled(ctx):
        return None
    recipe = recipes.current(ctx).get(recipes.recipe_id_of(tool))
    if recipe is None or not recipe.here or recipe.error or not os.path.exists(recipe.present):
        return None
    return recipe


def _ask_recipes(ctx: "Context", tools: Sequence[str], prefs: Preferences) -> None:
    """Ask about each new or changed recipe in the run, once, before any of it runs.

    Excluded and held recipes are not asked about. Without a terminal, in a
    dry run, or in a command that does not ask, nothing is asked and the
    recipe is deferred by :func:`_resolve_recipe`.
    """
    from aiup.catalog import recipes

    for tool in tools:
        if not tool.startswith(RECIPE_PREFIX) or policy_reason(prefs, tool):
            continue
        recipe = _recipe_for(ctx, tool)
        if recipe is not None:
            recipes.ask_in_run(ctx, recipe)


def _resolve_recipe(ctx: "Context", job: Job, prefs: Preferences, installed_only: bool) -> None:
    """A ``usr:<ID>`` job: an approved recipe for this system whose tool is present."""
    from aiup.catalog import recipes

    gone = ABSENT if installed_only else "skipped"
    refused = ABSENT if installed_only else "failed"
    recipe_id = recipes.recipe_id_of(job.tool)
    if not recipes.enabled(ctx):
        job.stop(gone, recipes.OFF_NOTE)
        return
    loaded = recipes.current(ctx)
    if loaded.error:
        job.stop(refused, loaded.error)
        return
    recipe = loaded.get(recipe_id) if recipe_id else None
    if recipe is None:
        job.stop(refused, "No recipe named {} in {}.".format(recipe_id or job.tool, loaded.path))
        return
    if not recipe.here:
        job.stop(gone, "Recipe {} is for another system.".format(recipe.id))
        return
    if recipe.error:
        job.stop(refused, "Recipe {} refused: {}".format(recipe.id, recipe.error))
        return
    target = Target(channel=recipes.CHANNEL, package=recipe.id)
    job.op = "update"
    if not os.path.exists(recipe.present):
        job.stop(gone, "Not installed: {} was not found.".format(recipe.present))
        return
    job.target = target
    job.before = "unknown"
    reason = policy_reason(prefs, job.tool)
    if reason:
        job.stop("skipped", reason)
        return
    if not recipes.is_approved(ctx, recipe):
        job.stop("deferred", recipes.DEFERRED_NOTE.format(recipe.id))
        return
    provider = ctx.provider(recipes.CHANNEL)
    if provider is None:
        job.stop(refused, "Recipes do not run on this system yet.")
        return
    installed = provider.installed(ctx, target)
    if installed is None:
        job.stop(gone, "Not installed: {} was not found.".format(recipe.present))
        return
    job.provider, job.installed = provider, installed
    job.before = installed.version or "unknown"


# How a job for an id outside the catalog is resolved, by id prefix.
ID_RESOLVERS: Dict[str, Callable[["Context", Job, Preferences, bool], None]] = {
    PACKAGE_PREFIX: _resolve_package, RECIPE_PREFIX: _resolve_recipe}

# Run on the main thread with every id of a plan before the parallel reads, in order.
ID_PREPARERS: List[Callable[["Context", Sequence[str], Preferences], None]] = [_ask_recipes]


def _choose_op(job: Job, res: Resolution) -> None:
    if not res.installed:
        if job.op == "update" and not job.explicit:
            job.stop("skipped", "Not installed; install with: aiup only " + job.tool)
            return
        job.op = "install"
        return
    if job.installed is None:
        # Installed elsewhere: install on the active channel, then retire the old copies.
        job.op = "install"
        job.retire = res.retire
        job.notes.append("Moving from {} to {}.".format(
            " and ".join(channel_label(t.channel) for t, _ in res.installed), channel_label(job.channel)))
        move_note = hook_for(job.tool).move_note
        if move_note:
            job.notes.append(move_note)
        if res.kept_note:
            job.notes.append(res.kept_note)
        return
    job.retire = res.retire
    if job.op == "install":
        job.op = "update"


def _finish(ctx: "Context", job: Job) -> None:
    """Latest version, the self-updated rule, and the provider's action."""
    provider, target = job.provider, job.target
    if provider is None or target is None or job.system_manager:
        return
    if job.op == "update" and job.installed is not None:
        current = job.installed.version
        latest = read_latest(ctx, provider, target, job.tool, current, during_run=True)
        job.latest = latest
        kind = classify(current, latest)
        if kind == "skipped":
            job.stop("skipped", latest.managed)  # another updater owns it (Microsoft Store)
            return
        if kind == "self-updated":
            job.stop("self-updated", self_updated_note(current, channel_label(target.channel), latest.version))
            return
        firmware_auto = provider.name == "fwupd" and ctx.settings.extras_mode(ctx.os_name, "fwupd") == "auto"
        if kind == "current" and not ctx.force and not firmware_auto:
            job.stop("current", "")
            return
        report = _report_note(ctx, job, provider, latest, kind)
        if report:
            job.stop("skipped", report)
            return
    if job.op == "install" and not _can_provide(ctx, provider, target):
        where = channel_label(target.channel)
        moving = job.resolution is not None and bool(job.resolution.installed)
        job.stop("skipped" if moving else "failed",
                 "{} cannot install {} here: its configured repositories or remotes do not have it. "
                 "Nothing changed.".format(where, target.package))
        return
    try:
        action = provider.update(ctx, target) if job.op == "update" else provider.install(ctx, target)
    except NotImplementedError:
        job.stop("failed", channel_label(target.channel) + " support is not finished in this runtime yet.")
        return
    except (OSError, ValueError) as exc:
        job.stop("failed", "Could not plan {}: {}".format(job.tool, str(exc)[:160]))
        return
    job.action = action
    if action.note:
        job.notes.append(action.note)
    if not action.steps:
        job.stop(empty_result(action), action.note or "Nothing to run.")


def _report_note(ctx: "Context", job: Job, provider: "Provider", latest: Latest, kind: str) -> str:
    """The note for a package update a report lane lists without running, else "".

    A report-only provider never runs in a plain run; another
    report lane still runs when the package is asked for by name.
    """
    if not job.package or kind not in ("update", "unverified"):
        return ""
    manager = job.channel
    if not provider.report_only and ctx.settings.extras_mode(ctx.os_name, manager) != "report":
        return ""
    if job.explicit and manager != "fwupd" and not provider.report_only:
        return ""
    if provider.report_only:
        return latest.unverified_reason or PENDING_UPDATE_NOTE
    turn_on = "aiup settings extras {} auto updates it in a plain run.".format(manager)
    if kind == "unverified":
        return "Not updated: aiup only reports {} updates here and could not read the newest version. {}".format(
            manager, turn_on)
    if latest.version:
        return "Update available: {}. {}".format(latest.version, turn_on)
    return (latest.unverified_reason or PENDING_UPDATE_NOTE) + " " + turn_on


def group_bulk(ctx: "Context", jobs: List[Job]) -> List[Job]:
    """One bulk job per manager that can update its packages together (section 6.8).

    Two or more package updates on one manager become ``pkg:M:*`` when the
    provider's ``bulk_update`` gives steps; a manager without
    ``targeted_update`` (mise: it may replace a lane's runtime) always does,
    so it runs before the lanes start. The bulk job takes the place of the
    first package job; its note lists the packages and versions.
    """
    groups: Dict[str, List[Job]] = {}
    for job in jobs:
        if job.package and job.status == "run" and job.op == "update" and job.provider is not None \
                and job.target is not None and job.target.package != BULK_NAME:
            groups.setdefault(job.provider.name, []).append(job)
    replaced: Dict[int, Optional[Job]] = {}
    for manager, group in groups.items():
        provider = group[0].provider
        if provider is None or (len(group) < 2 and provider.targeted_update):
            continue
        bulk = _bulk_job(ctx, manager, provider, group, jobs)
        if bulk is None:
            continue
        replaced[id(group[0])] = bulk
        for job in group[1:]:
            replaced[id(job)] = None
    if not replaced:
        return jobs
    out: List[Job] = []
    for job in jobs:
        if id(job) not in replaced:
            out.append(job)
            continue
        bulk = replaced[id(job)]
        if bulk is not None:
            out.append(bulk)
    return out


def _bulk_job(ctx: "Context", manager: str, provider: "Provider", group: Sequence[Job],
              jobs: Sequence[Job]) -> Optional[Job]:
    names = [job.target.package for job in group if job.target is not None]
    allowed = {job.target.package for job in jobs
               if job.package and job.channel == manager and job.target is not None
               and job.status in ("run", "current")}
    try:
        present = [r.name for r in provider.extras(ctx) or () if r.name and r.explicit]
        skip = [name for name in dict.fromkeys(present) if name not in allowed]
        steps = list(provider.bulk_update(ctx, names, skip) or ())
    except (OSError, ValueError, NotImplementedError):
        return None
    if not steps:
        return None
    try:
        installed = provider.installed(ctx, Target(channel=manager, package=BULK_NAME))
    except (OSError, ValueError, NotImplementedError):
        installed = None
    if installed is None:
        installed = Installed(_bulk_count_label(len(names), provider.bulk_label), None, "user", manager)
    tool = bulk_id(manager)
    notes = ["Updates together: " + ", ".join(_bulk_part(job) for job in group) + "."]
    notes.extend(n for job in group for n in job.notes if n)
    return Job(tool=tool, op="update", explicit=any(job.explicit for job in group),
               target=Target(channel=manager, package=BULK_NAME), provider=provider, installed=installed,
               latest=Latest("", manager, pending=True), before=installed.version or "unknown",
               action=Action(tool=tool, op="update", channel=manager, steps=tuple(steps)), notes=notes)


def _bulk_part(job: Job) -> str:
    """One package in a bulk job's note: "ruff 0.6.1 to 0.6.2", or "ruff 0.6.1" when no version is known."""
    name = job.target.package if job.target is not None else job.tool
    newer = job.latest.version if job.latest is not None else ""
    return "{} {} to {}".format(name, job.before, newer) if newer else "{} {}".format(name, job.before)


def _can_provide(ctx: "Context", provider: "Provider", target: Target) -> bool:
    """``Provider.can_provide``; a read that fails counts as yes, so the install itself reports it."""
    try:
        return bool(provider.can_provide(ctx, target))
    except (AttributeError, NotImplementedError, OSError, ValueError):
        return True


def empty_result(action: Action) -> str:
    """The one rule for an action without steps: it never counts as done.

    The provider's ``action.result`` says how to report it (skipped,
    deferred, self-updated or failed) and ``action.note`` says why. Without a
    result, an install is failed and an update or a removal is skipped.
    """
    if action.result in EMPTY_RESULTS:
        return action.result
    return "failed" if action.op == "install" else "skipped"


def plan_note(job: Job) -> str:
    """Notes collected while planning, as one line."""
    return " ".join(dict.fromkeys(n for n in job.notes if n))
