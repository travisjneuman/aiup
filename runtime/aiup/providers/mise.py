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
import re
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


_FLOATING_SPECS = frozenset({"", "latest", "lts", "stable", "current", "nightly", "canary", "beta", "rc", "system"})
_NUMERIC_PREFIX = re.compile(r"^v?(\d+(?:\.\d+)*)(?:\.[xX*])?$")
_NUMERIC_EXACT = re.compile(r"^v?(\d+(?:\.\d+)*[-+][0-9A-Za-z.+-]+)$")
_NAMED_PREFIX = re.compile(r"^([A-Za-z][A-Za-z0-9_]*-\d+(?:\.\d+)*)$")


class Tool(NamedTuple):
    """One tool the global mise config pins."""

    name: str           # "node", "npm:prettier", "cargo:ripgrep" ...
    version: str
    path: str           # install folder, "" when unknown
    requested: str = "" # configured version pin or range, "" when unknown


class OutdatedTool(NamedTuple):
    """One tool reported by ``mise outdated --json``."""

    name: str
    requested: str
    current: str
    latest: str
    upgradable: bool    # True when ``mise upgrade`` will install ``latest`` without ``--bump``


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
            requested = row.get("requested_version")
            tools[name] = Tool(
                name,
                version if isinstance(version, str) else "",
                path if isinstance(path, str) else "",
                requested if isinstance(requested, str) else "",
            )
        return tools
    return _MEMO.get("ls:" + mise, read)


def _within_pin(requested: str, latest: str, bump: object = None) -> bool:
    """True when ``latest`` satisfies ``requested`` without rewriting the user's mise config."""
    if isinstance(bump, str) and bump.strip():
        return False
    spec = requested.strip()
    if spec.startswith("prefix:"):
        spec = spec[len("prefix:"):].strip()
    if spec.lower() in _FLOATING_SPECS:
        return True
    lat = latest.strip().lstrip("v")
    matched = _NUMERIC_PREFIX.match(spec)
    if matched:
        req = matched.group(1)
        return lat == req or lat.startswith(req + ".") or lat.startswith(req + "-") or lat.startswith(req + "+")
    exact = _NUMERIC_EXACT.match(spec)
    if exact:
        return lat == exact.group(1)
    named = _NAMED_PREFIX.match(spec)
    if named:
        req_l = named.group(1).lower()
        lat_l = latest.strip().lower()
        return (lat_l == req_l or lat_l.startswith(req_l + ".")
                or lat_l.startswith(req_l + "-") or lat_l.startswith(req_l + "+"))
    return True


def _pin_held_note(info: OutdatedTool) -> str:
    """Explain why a newer version is skipped due to the user's mise config pin."""
    pin = info.requested or info.current
    if pin:
        return ("Pinned to {} in your mise config ({} available; "
                "run mise upgrade --bump {} to change the pin).").format(pin, info.latest, info.name)
    return ("Held back by your mise config pin ({} available; "
            "run mise upgrade --bump {} to change the pin).").format(info.latest, info.name)


def outdated_details(ctx: "Context") -> Optional[Dict[str, OutdatedTool]]:
    """Structured ``mise outdated --json`` entries, separating in-pin upgrades from pin-held tools."""
    mise = which(ctx, "mise")
    if not mise:
        return None

    def read() -> Optional[Dict[str, OutdatedTool]]:
        out = _read(ctx, _home_argv(ctx, mise, "outdated", "--json"), _OUTDATED_TIMEOUT)
        data = _json(out)
        if data is None:
            return None
        pinned = pinned_tools(ctx)
        # Keyed by tool name in current mise; a list of rows with "name" in older ones.
        rows = list(data.items()) if isinstance(data, dict) else [("", r) for r in data] if isinstance(data, list) else []
        found: Dict[str, OutdatedTool] = {}
        for key, row in rows:
            if not isinstance(row, dict):
                continue
            name, latest = row.get("name") or key, row.get("latest")
            if not (isinstance(name, str) and name and isinstance(latest, str) and latest):
                continue
            tool = pinned.get(name)
            raw_req = row.get("requested")
            requested = raw_req if isinstance(raw_req, str) and raw_req else (tool.requested if tool is not None else "")
            raw_cur = row.get("current")
            current = raw_cur if isinstance(raw_cur, str) and raw_cur else (tool.version if tool is not None else "")
            if current and current == latest:
                continue
            upgradable = _within_pin(requested, latest, row.get("bump"))
            found[name] = OutdatedTool(name, requested, current, latest, upgradable)
        return found
    return _MEMO.get("outdated:" + mise, read)


def outdated_versions(ctx: "Context") -> Optional[Dict[str, str]]:
    """Tool -> newest upgradable version inside its pin, from ``mise outdated --json``; None when it did not answer."""
    details = outdated_details(ctx)
    if details is None:
        return None
    return {name: info.latest for name, info in details.items() if info.upgradable}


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

    def bulk_installed(self, ctx: "Context") -> Optional[Installed]:
        """``installed`` for the bulk target, using singular/plural grammar."""
        count = len(pinned_tools(ctx))
        if not count:
            return None
        unit = "tool" if count == 1 else "tools"
        return Installed("{} {}".format(count, unit), None, "user", self.name)

    def installed(self, ctx: "Context", target: Target) -> Optional[Installed]:
        if is_bulk(target):
            return self.bulk_installed(ctx)
        tool = pinned_tools(ctx).get(target.package)
        if tool is None:
            return None
        return Installed(tool.version, tool.path or None, "user", self.name)

    def outdated(self, ctx: "Context") -> Mapping[str, Latest]:
        details = outdated_details(ctx)
        if details is None:
            return {}
        pinned = pinned_tools(ctx)
        rows = {name: Latest(tool.version, "mise") for name, tool in pinned.items() if tool.version}
        for name, info in details.items():
            if name not in pinned:
                continue
            if info.upgradable:
                rows[name] = Latest(info.latest, "mise")
            else:
                rows[name] = Latest("", "mise", managed=_pin_held_note(info))
        return rows

    def latest(self, ctx: "Context", target: Target, timeout: float) -> Latest:
        if is_bulk(target):
            return Latest("", "mise", "aiup reads each mise tool on its own")
        details = outdated_details(ctx)
        if details is None:
            return Latest("", "mise", "mise outdated did not answer")
        info = details.get(target.package)
        if info is not None:
            if info.upgradable:
                return Latest(info.latest, "mise")
            return Latest("", "mise", managed=_pin_held_note(info))
        tool = pinned_tools(ctx).get(target.package)
        if tool is None or not tool.version:
            return Latest("", "mise", "mise does not list " + target.package)
        return Latest(tool.version, "mise")

    def install(self, ctx: "Context", target: Target) -> Action:
        return empty_action(target, "install", "aiup does not add tools to your mise config. Add one with: "
                            "mise use " + target.package)

    def update(self, ctx: "Context", target: Target) -> Action:
        if not which(ctx, "mise"):
            return empty_action(target, "update", "mise is not on PATH.")
        if is_bulk(target):
            tools = pinned_tools(ctx)
            if not tools:
                return empty_action(target, "update", "Your global mise config pins no tools.")
            details = outdated_details(ctx)
            if details is not None:
                upgradable = sorted(n for n in tools if n in details and details[n].upgradable)
                held = sorted(n for n in tools if n in details and not details[n].upgradable)
                if not upgradable:
                    if held:
                        return empty_action(
                            target, "update",
                            "Held back by mise config pins: " + ", ".join(held) + ".",
                            result="skipped",
                        )
                    return empty_action(
                        target, "update",
                        "All mise tools are up to date within their config pins.",
                        result="skipped",
                    )
                steps = self.bulk_update(ctx, upgradable, ())
                note = ("Held back by mise config pins: " + ", ".join(held) + ".") if held else ""
                return Action(tool=target.package, op="update", channel=self.name, steps=tuple(steps), note=note)
            names = sorted(tools)
        else:
            details = outdated_details(ctx)
            info = details.get(target.package) if details is not None else None
            if info is not None and not info.upgradable:
                return empty_action(target, "update", _pin_held_note(info), result="skipped")
            names = [target.package]
        steps = self.bulk_update(ctx, names, ())
        if not steps:
            return empty_action(target, "update", "Your global mise config pins no tools.")
        return Action(tool=target.package, op="update", channel=self.name, steps=tuple(steps))

    def bulk_update(self, ctx: "Context", names: Sequence[str], skip: Sequence[str]) -> List[Step]:
        """``mise upgrade NAME...``: always by name, skipping tools held back by user config pins."""
        mise = which(ctx, "mise")
        if not mise:
            return []
        details = outdated_details(ctx)
        picked = tuple(dict.fromkeys(
            n for n in names
            if n and (details is None or n not in details or details[n].upgradable)
        ))
        if not picked:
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

