"""The provider interface (design doc section 6.2).

Providers describe; the engine acts. A provider never runs a mutating command
itself. It returns :class:`Action` objects and the engine runs their steps,
which keeps dry-run, logging, progress, sudo handling and Ctrl-C in one place.

Reads go through ``ctx.run_read(argv, timeout, max_bytes, cwd=, env=)`` and
HTTP reads through ``ctx.net``.

The optional hooks at the end (``can_provide`` to ``explain_exit``) have safe
defaults, so the engine calls them on every provider: ``lock_held`` before
any step, ``explain_exit`` when a step ends with a non-zero status,
``forget`` after every step that ran, ``notices`` after ``aiup system``, and
``can_provide`` before an install. ``unavailable_reason`` and ``owns_many``
are for doctor and detection.

Package lanes (design doc section 6.8): ``extras`` lists the packages a plain
run may update for this manager (the default is ``inventory``), and
``bulk_update`` returns the steps that upgrade many of them in one command.
A bulk job's target has the package :data:`BULK_PACKAGE`; a provider that
offers ``bulk_update`` answers ``installed`` for that target with
``bulk_installed``. ``bulk_only`` providers have no per-package updates (VS
Code extensions, firmware); ``report_only`` providers never run a step in a
plain run.

An action without steps is never a success. Set ``Action.result`` to
"skipped", "deferred", "self-updated" or "failed" and say why in
``Action.note``; without a result an install counts as failed and an update
or removal as skipped.

A provider module defines one subclass of :class:`Provider` whose ``name`` is
its channel. The registry in :mod:`aiup.providers` finds it, or a module-level
``PROVIDER`` instance when the module sets one.
"""

from __future__ import annotations

import re
import threading
import time
from typing import TYPE_CHECKING, Callable, Dict, FrozenSet, Iterable, List, Mapping, Optional, Sequence, Tuple, TypeVar

from aiup.model import Action, Installed, Latest, Ownership, PackageRecord, Step, Target

if TYPE_CHECKING:
    from aiup.engine.context import Context

__all__ = ["Action", "BULK_PACKAGE", "Installed", "Latest", "Ownership", "PackageRecord", "Provider", "ReadMemo",
           "Step", "Target", "is_bulk", "local_spec"]

_T = TypeVar("_T")

PROVIDER_SCOPES = ("user", "system", "mixed")
# The package of a bulk job (``pkg:<manager>:*``): every package of the manager a run updates.
BULK_PACKAGE = "*"


def is_bulk(target: Target) -> bool:
    """True for the target of a bulk job."""
    return target.package == BULK_PACKAGE


# A Node package spec or resolved location that is not the registry: a folder,
# a link, a tarball URL or git (npm, pnpm and bun write these).
_LOCAL_SPEC = re.compile(r"^(?:file:|link:|git[+:@]|github:|gitlab:|bitbucket:|gist:|portal:|workspace:|https?:"
                         r"|\.\.?[/\\]|~[/\\]|/|\\|[A-Za-z]:[\\/])", re.IGNORECASE)


def local_spec(text: str) -> bool:
    """True for a Node package spec that does not come from the registry (``file:``, ``link:``, git, a path, a URL)."""
    return bool(_LOCAL_SPEC.match(text.strip()))


class ReadMemo:
    """Reads remembered for a short time, one per key. ``forget`` drops them all.

    A provider keeps one per slow read (``mise ls --json``) and calls
    ``forget`` from its own ``forget``, which the engine calls after every
    step that ran.
    """

    def __init__(self, ttl: float = 60.0) -> None:
        self._ttl = ttl
        self._lock = threading.Lock()
        self._data: Dict[str, Tuple[float, object]] = {}

    def get(self, key: str, read: Callable[[], _T]) -> _T:
        """The remembered value for ``key``, else ``read()`` (remembered)."""
        with self._lock:
            hit = self._data.get(key)
            if hit is not None and time.monotonic() - hit[0] < self._ttl:
                return hit[1]  # type: ignore[return-value]
        value = read()
        with self._lock:
            self._data[key] = (time.monotonic(), value)
        return value

    def forget(self) -> None:
        with self._lock:
            self._data.clear()


class Provider:
    """One install channel. Subclasses set the class attributes and the reads."""

    name: str = ""                      # channel name, section 6.3
    oses: FrozenSet[str] = frozenset()  # {"linux"}, {"windows"}, {"linux", "windows", "darwin"}
    scope: str = "user"                 # "user" | "system" | "mixed"
    lane: str = "main"                  # lane key for parallel runs (section 9.1)
    exclusive: bool = False             # True: runs alone, never beside another lane
    targeted_update: bool = True        # False: one package cannot be updated safely (pacman)
    bulk_only: bool = False             # True: one bulk job, no per-package updates (section 6.8)
    report_only: bool = False           # True: a plain run lists updates and never runs a step
    bulk_label: str = "packages"        # what bulk_installed counts ("3 packages")

    def available(self, ctx: "Context") -> bool:
        """True when this channel's manager is present and usable here."""
        raise NotImplementedError(self.name + ".available")

    def installed(self, ctx: "Context", target: Target) -> Optional[Installed]:
        """The copy this channel installed, or None."""
        raise NotImplementedError(self.name + ".installed")

    def latest(self, ctx: "Context", target: Target, timeout: float) -> Latest:
        """The newest version this channel offers for the target."""
        raise NotImplementedError(self.name + ".latest")

    def outdated(self, ctx: "Context") -> Mapping[str, Latest]:
        """Optional bulk read of outdated packages, keyed by package."""
        return {}

    def inventory(self, ctx: "Context") -> Iterable[PackageRecord]:
        """Every package this manager has installed (section 8)."""
        return ()

    def install(self, ctx: "Context", target: Target) -> Action:
        """Steps that install the target."""
        raise NotImplementedError(self.name + ".install")

    def update(self, ctx: "Context", target: Target) -> Action:
        """Steps that update the target."""
        raise NotImplementedError(self.name + ".update")

    def remove(self, ctx: "Context", target: Target) -> Action:
        """Steps that remove the target."""
        raise NotImplementedError(self.name + ".remove")

    def owns(self, ctx: "Context", path: str) -> Optional[Ownership]:
        """Which package of this manager owns ``path``, or None."""
        return None

    def system_upgrade(self, ctx: "Context") -> Optional[Action]:
        """``aiup system`` steps. Only system-scope providers return one."""
        return None

    def metadata_refresh(self, ctx: "Context") -> Optional[Action]:
        """A metadata refresh (apt-get update); the engine runs it at most once per run."""
        return None

    # ----- optional hooks with defaults ------------------------------------------

    def can_provide(self, ctx: "Context", target: Target) -> bool:
        """True when this channel can install the target here (its repository has it).

        Asked before an install only. The default trusts the catalog.
        """
        return True

    def lock_held(self, ctx: "Context") -> str:
        """A note while another process holds this manager's lock, else ""."""
        return ""

    def notices(self, ctx: "Context") -> Tuple[str, ...]:
        """Lines to show after ``aiup system`` (pacman: new .pacnew files)."""
        return ()

    def owns_many(self, ctx: "Context", paths: Sequence[str]) -> Dict[str, Ownership]:
        """Ownership for many paths at once; the default asks ``owns`` for each."""
        found: Dict[str, Ownership] = {}
        for path in paths:
            owner = self.owns(ctx, path)
            if owner is not None:
                found[path] = owner
        return found

    def unavailable_reason(self, ctx: "Context") -> str:
        """Why this channel cannot be used here, for doctor; "" when it can or nothing is known."""
        return ""

    def forget(self) -> None:
        """Drop cached reads; the engine calls it after every step that ran."""
        return None

    def explain_exit(self, op: str, code: Optional[int]) -> Optional[Tuple[str, str]]:
        """``(result, note)`` for a non-zero exit status, or None for no reading.

        ``result`` is one of failed, deferred, cancelled, skipped, unchanged,
        self-updated, or "" to keep the engine's own result and add the note.
        On a status in ``Step.ok_codes`` only the note is used.
        """
        return None

    # ----- package lanes (section 6.8) -------------------------------------------

    def extras(self, ctx: "Context") -> Iterable[PackageRecord]:
        """Packages a plain run may update for this manager; the default is ``inventory``.

        The engine still keeps only explicit, user-scope rows. npm narrows this
        to the active Node and aiup's own prefix.
        """
        return self.inventory(ctx)

    def bulk_update(self, ctx: "Context", names: Sequence[str], skip: Sequence[str]) -> List[Step]:
        """Steps that update ``names`` together, or [] when this manager cannot.

        ``names`` are the packages the run updates; ``skip`` are the packages
        it must leave alone (held, excluded, or owned by a catalog tool or
        another lane). A provider whose bulk command cannot leave ``skip``
        alone returns [] when ``skip`` is not empty, and the engine updates
        each package on its own.
        """
        return []

    def bulk_installed(self, ctx: "Context") -> Optional[Installed]:
        """``installed`` for the bulk target: a count of the packages a run may update."""
        try:
            count = sum(1 for record in self.extras(ctx) or () if record.name)
        except (OSError, ValueError, NotImplementedError):
            return None
        if not count:
            return None
        return Installed("{} {}".format(count, self.bulk_label), None, "user", self.name)

    def supports(self, os_name: str) -> bool:
        """True when this provider runs on ``os_name``."""
        return os_name in self.oses

    def __repr__(self) -> str:
        return "<Provider {}>".format(self.name or type(self).__name__)
