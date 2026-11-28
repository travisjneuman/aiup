"""Tools that mise pins in your global config (design doc sections 6.3 and 6.8).

Inventory is ``mise ls --global --json``: only tools your global mise config
asks for count, so a version you installed by hand and never pinned, and a
tool only a project folder's config pins, are left alone. ``mise outdated
--json`` gives the newest version inside each pin, and ``mise upgrade
NAME...`` updates inside the pin. aiup never passes ``--bump``, so your mise
config is never rewritten.

Every mise command aiup runs starts in your home folder (``mise -C HOME``,
and the read runs there too), so the folder you run aiup in never decides
what mise reads or upgrades. The mise binary itself is a catalog tool; this
provider handles the tools inside mise.

mise may replace a runtime another lane uses (Node under npm), so it is
not ``targeted_update``: the engine runs its one bulk job before the
parallel lanes start. A plain run leaves out a runtime whose install folder
holds another lane's packages (``engine.plan``); name it to upgrade it.
"""

from __future__ import annotations

import json
from typing import TYPE_CHECKING, Any, Dict, Iterable, List, Mapping, NamedTuple, Optional, Sequence, Tuple

from aiup.model import Action, Installed, Latest, Ownership, PackageRecord, Step, Target
from aiup.providers.base import Provider, ReadMemo, is_bulk
from aiup.providers.script import ALL_OSES, empty_action, home, path_inside, real_path, which

if TYPE_CHECKING:
    from aiup.engine.context import Context

_READ_TIMEOUT = 30.0
_OUTDATED_TIMEOUT = 60.0
_READ_MAX = 8 * 1024 * 1024
_UPDATE_TIMEOUT = 30 * 60.0
_MEMO = ReadMemo()


class Tool(NamedTuple):
    """One tool the global mise config pins."""

    name: str           # "node", "npm:prettier", "cargo:ripgrep" ...
    version: str
    path: str           # install folder, "" when unknown


def _home_argv(ctx: "Context", mise: str, *args: str) -> Tuple[str, ...]:
    """``mise -C HOME ARGS``: mise starts in the home folder, never in the folder aiup runs in."""
    return (mise, "-C", str(home(ctx))) + args


def _read(ctx: "Context", argv: Sequence[str], timeout: float) -> Optional[str]:
    """A read-only mise command run in the home folder; stdout, or None when it failed."""
    try:
        result: Any = ctx.run_read(argv, timeout, _READ_MAX, cwd=str(home(ctx)))
    except (OSError, ValueError):
        return None
    if not getattr(result, "ok", False):
        return None
    out = getattr(result, "stdout", "")
    return out if isinstance(out, str) else None


def _json(text: Optional[str]) -> object:
    try:
        return json.loads(text) if text else None
    except ValueError:
        return None


def _pick(rows: object) -> Optional[Dict[str, object]]:
    """The installed, pinned entry of one tool: the active one first."""
    pinned = [r for r in rows if isinstance(r, dict) and r.get("source") and r.get("installed", True)] \
        if isinstance(rows, list) else []
    active = [r for r in pinned if r.get("active")]
    return (active or pinned or [None])[0]


def pinned_tools(ctx: "Context") -> Dict[str, Tool]:
    """Tools the global mise config pins and that are installed, from ``mise ls --global --json``."""
    mise = which(ctx, "mise")
    if not mise:
        return {}

    def read() -> Dict[str, Tool]:
        data = _json(_read(ctx, _home_argv(ctx, mise, "ls", "--global", "--json"), _READ_TIMEOUT))
        tools: Dict[str, Tool] = {}
        for name, rows in data.items() if isinstance(data, dict) else ():
            row = _pick(rows)
            if row is None or not isinstance(name, str):
                continue
            version, path = row.get("version"), row.get("install_path")
            tools[name] = Tool(name, version if isinstance(version, str) else "", path if isinstance(path, str) else "")
        return tools
    return _MEMO.get("ls:" + mise, read)


def outdated_versions(ctx: "Context") -> Optional[Dict[str, str]]:
    """Tool -> newest version inside its pin, from ``mise outdated --json``; None when it did not answer."""
    mise = which(ctx, "mise")
    if not mise:
        return None

    def read() -> Optional[Dict[str, str]]:
        out = _read(ctx, _home_argv(ctx, mise, "outdated", "--json"), _OUTDATED_TIMEOUT)
        data = _json(out)
        if data is None:
            return None
        # Keyed by tool name in current mise; a list of rows with "name" in older ones.
        rows = list(data.items()) if isinstance(data, dict) else [("", r) for r in data] if isinstance(data, list) else []
        found: Dict[str, str] = {}
        for key, row in rows:
            if not isinstance(row, dict):
                continue
            name, latest = row.get("name") or key, row.get("latest")
            if isinstance(name, str) and name and isinstance(latest, str) and latest:
                found[name] = latest
        return found
    return _MEMO.get("outdated:" + mise, read)


class MiseProvider(Provider):
    """Tools pinned in the global mise config."""

    name = "mise"
    oses = ALL_OSES
    scope = "user"
    lane = "mise"
    exclusive = False
    targeted_update = False     # may replace a lane's runtime: runs before the lanes, as one job
    bulk_label = "tools"

    def available(self, ctx: "Context") -> bool:
        return which(ctx, "mise") is not None

    def forget(self) -> None:
        _MEMO.forget()

    def installed(self, ctx: "Context", target: Target) -> Optional[Installed]:
        if is_bulk(target):
            return self.bulk_installed(ctx)
        tool = pinned_tools(ctx).get(target.package)
        if tool is None:
            return None
        return Installed(tool.version, tool.path or None, "user", self.name)

    def outdated(self, ctx: "Context") -> Mapping[str, Latest]:
        newer = outdated_versions(ctx)
        if newer is None:
            return {}
        rows = {name: Latest(tool.version, "mise") for name, tool in pinned_tools(ctx).items() if tool.version}
        rows.update({name: Latest(version, "mise") for name, version in newer.items()})
        return rows

    def latest(self, ctx: "Context", target: Target, timeout: float) -> Latest:
        if is_bulk(target):
            return Latest("", "mise", "aiup reads each mise tool on its own")
        newer = outdated_versions(ctx)
        if newer is None:
            return Latest("", "mise", "mise outdated did not answer")
        if target.package in newer:
            return Latest(newer[target.package], "mise")
        tool = pinned_tools(ctx).get(target.package)
        if tool is None or not tool.version:
            return Latest("", "mise", "mise does not list " + target.package)
        return Latest(tool.version, "mise")

    def install(self, ctx: "Context", target: Target) -> Action:
        return empty_action(target, "install", "aiup does not add tools to your mise config. Add one with: "
                            "mise use " + target.package)

    def update(self, ctx: "Context", target: Target) -> Action:
        names = sorted(pinned_tools(ctx)) if is_bulk(target) else [target.package]
        steps = self.bulk_update(ctx, names, ())
        if not steps:
            return empty_action(target, "update", "mise is not on PATH." if not which(ctx, "mise")
                                else "Your global mise config pins no tools.")
        return Action(tool=target.package, op="update", channel=self.name, steps=tuple(steps))

    def bulk_update(self, ctx: "Context", names: Sequence[str], skip: Sequence[str]) -> List[Step]:
        """``mise upgrade NAME...``: always by name, so tools a catalog entry or another lane owns stay put."""
        mise = which(ctx, "mise")
        picked = tuple(dict.fromkeys(n for n in names if n))
        if not mise or not picked:
            return []
        return [Step(argv=_home_argv(ctx, mise, "upgrade") + picked, label="mise upgrade " + " ".join(picked),
                     timeout=_UPDATE_TIMEOUT)]

    def remove(self, ctx: "Context", target: Target) -> Action:
        return empty_action(target, "remove", "aiup leaves mise tools to mise. Remove one with: "
                            "mise uninstall " + target.package)

    def owns(self, ctx: "Context", path: str) -> Optional[Ownership]:
        resolved = real_path(path)
        for tool in pinned_tools(ctx).values():
            if tool.path and path_inside(resolved, real_path(tool.path)):
                return Ownership(self.name, tool.name, "exact")
        return None

    def inventory(self, ctx: "Context") -> Iterable[PackageRecord]:
        return tuple(PackageRecord(self.name, tool.name, tool.version, "user", True,
                                   (tool.path,) if tool.path else ())
                     for tool in sorted(pinned_tools(ctx).values()))

