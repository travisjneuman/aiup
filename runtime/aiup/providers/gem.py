"""Ruby gems in your user gem folder (design doc sections 6.3 and 6.8).

Only gems under ``Gem.user_dir`` count; gems in the system Ruby belong to
the system package manager and stay with ``aiup system``. Inventory reads
the ``specifications`` folder there. ``gem outdated`` gives the newest
versions in one read, with RubyGems.org as the fallback for one gem.
Updates are ``gem update --user-install NAME...``, always by name, so a
system gem is never touched.

A gem counts as installed on request when it has commands, or when no other
user gem needs it at run time (from the ``add_runtime_dependency`` lines of
the installed specifications). Other dependencies are not listed or updated
by the lane; ``gem update`` brings them along with the gem that needs them.
"""

from __future__ import annotations

import os
import re
import urllib.parse
from pathlib import Path
from typing import TYPE_CHECKING, Dict, Iterable, List, Mapping, NamedTuple, Optional, Sequence, Tuple

from aiup.engine.cache import read_text_bounded
from aiup.model import Action, Installed, Latest, Ownership, PackageRecord, Step, Target
from aiup.providers.base import Provider, ReadMemo, is_bulk
from aiup.providers.script import (
    ALL_OSES, batch_args_safe, empty_action, is_windows, path_inside, read_command, real_path, which,
)
from aiup.versions import version_cmp

if TYPE_CHECKING:
    from aiup.engine.context import Context

_SPEC = re.compile(r"^(.+?)-(\d[^-]*)(?:-.+)?\.gemspec$")
_EXECUTABLES = re.compile(r"\.executables\s*=\s*\[([^\]]*)\]")
_QUOTED = re.compile(r"\"([^\"]+)\"")
# Installed specifications are written by Gem::Specification#to_ruby:
# ``s.add_runtime_dependency(%q<name>.freeze, [...])`` (``add_dependency`` in some versions).
_RUNTIME_DEP = re.compile(r"\.add_(?:runtime_)?dependency\s*\(?\s*(?:%q<([^>]+)>|\"([^\"]+)\"|'([^']+)')")
_OUTDATED_LINE = re.compile(r"^(\S+) \(([^ ]+) < ([^)\s]+)\)")
_SPEC_MAX = 256 * 1024
_OUTDATED_TIMEOUT = 60.0
_UPDATE_TIMEOUT = 30 * 60.0
_MEMO = ReadMemo()


class Gem(NamedTuple):
    """One gem in the user gem folder (its newest installed version)."""

    name: str
    version: str
    commands: Tuple[str, ...]   # paths of its commands in the user bin folder
    executables: bool = False   # its specification names commands
    needs: Tuple[str, ...] = ()  # gems it needs at run time


def _ruby(ctx: "Context") -> Optional[str]:
    return which(ctx, "ruby")


def _gem(ctx: "Context") -> Optional[str]:
    return which(ctx, "gem")


def user_dir(ctx: "Context") -> Optional[Path]:
    """``Gem.user_dir`` of the Ruby on PATH."""
    ruby = _ruby(ctx)
    if not ruby:
        return None

    def read() -> Optional[Path]:
        out = (read_command(ctx, (ruby, "-e", "print Gem.user_dir")) or "").strip()
        return Path(out) if out and os.path.isabs(out) else None
    return _MEMO.get("user-dir:" + ruby, read)


def _read_spec(spec: Path, bin_dir: Path, windows: bool) -> Tuple[Tuple[str, ...], bool, Tuple[str, ...]]:
    """(command paths in the user bin folder, names any commands, run-time dependencies) of one specification."""
    text = read_text_bounded(spec, _SPEC_MAX) or ""
    found = _EXECUTABLES.search(text)
    names = _QUOTED.findall(found.group(1)) if found else []
    out: List[str] = []
    for name in names:
        for candidate in ((name + ".bat", name) if windows else (name,)):
            path = bin_dir / candidate
            if path.is_file():
                out.append(str(path))
                break
    needs = tuple(dict.fromkeys(next(g for g in m.groups() if g) for m in _RUNTIME_DEP.finditer(text)))
    return tuple(out), bool(names), needs


def explicit_names(gems: Mapping[str, Gem]) -> Tuple[str, ...]:
    """Gems installed on request: those with commands, or that no other user gem needs at run time."""
    needed = {dep for g in gems.values() for dep in g.needs if dep != g.name}
    return tuple(sorted(name for name, g in gems.items() if g.executables or name not in needed))


def user_gems(ctx: "Context") -> Dict[str, Gem]:
    """Gems in the user gem folder, newest version of each."""
    root = user_dir(ctx)
    if root is None:
        return {}

    def read() -> Dict[str, Gem]:
        specs = root / "specifications"
        gems: Dict[str, Gem] = {}
        try:
            entries = sorted(specs.iterdir()) if specs.is_dir() else []
        except OSError:
            return gems
        windows = is_windows(ctx)
        for spec in entries:
            match = _SPEC.match(spec.name)
            if not match:
                continue
            name, version = match.group(1), match.group(2)
            held = gems.get(name)
            if held is not None and version_cmp(held.version, version) >= 0:
                continue
            commands, executables, needs = _read_spec(spec, root / "bin", windows)
            gems[name] = Gem(name, version, commands, executables, needs)
        return gems
    return _MEMO.get("gems:" + str(root), read)


def outdated_versions(ctx: "Context") -> Optional[Dict[str, str]]:
    """Gem -> newest version from ``gem outdated``; None when it did not answer."""
    gem = _gem(ctx)
    if not gem:
        return None

    def read() -> Optional[Dict[str, str]]:
        out = read_command(ctx, (gem, "outdated"), timeout=_OUTDATED_TIMEOUT)
        if out is None:
            return None
        found: Dict[str, str] = {}
        for line in out.splitlines():
            match = _OUTDATED_LINE.match(line.strip())
            if match:
                found[match.group(1)] = match.group(3)
        return found
    return _MEMO.get("outdated:" + gem, read)


class GemProvider(Provider):
    """Gems installed with ``gem install --user-install``."""

    name = "gem"
    oses = ALL_OSES
    scope = "user"
    lane = "ruby"
    exclusive = False
    targeted_update = True
    bulk_label = "gems"

    def available(self, ctx: "Context") -> bool:
        return _gem(ctx) is not None and user_dir(ctx) is not None

    def forget(self) -> None:
        _MEMO.forget()

    def installed(self, ctx: "Context", target: Target) -> Optional[Installed]:
        if is_bulk(target):
            return self.bulk_installed(ctx)
        found = user_gems(ctx).get(target.package)
        if found is None:
            return None
        root = user_dir(ctx)
        path = found.commands[0] if found.commands else (str(root / "gems") if root is not None else None)
        return Installed(found.version, path, "user", self.name)

    def outdated(self, ctx: "Context") -> Mapping[str, Latest]:
        newer = outdated_versions(ctx)
        if newer is None:
            return {}
        rows = {name: Latest(g.version, "rubygems") for name, g in user_gems(ctx).items()}
        rows.update({name: Latest(v, "rubygems") for name, v in newer.items() if name in rows})
        return rows

    def latest(self, ctx: "Context", target: Target, timeout: float) -> Latest:
        if is_bulk(target):
            return Latest("", "rubygems", "aiup reads each gem on its own")
        url = "https://rubygems.org/api/v1/versions/" + urllib.parse.quote(target.package, safe="") + "/latest.json"
        try:
            data = ctx.net.fetch_json(url, timeout=timeout)
        except Exception:  # noqa: BLE001  a failed read is an unverified answer, never a crash
            data = None
        version = data.get("version") if isinstance(data, dict) else None
        if isinstance(version, str) and version and version != "unknown":
            return Latest(version, "rubygems")
        return Latest("", "rubygems", "RubyGems.org did not answer")

    def install(self, ctx: "Context", target: Target) -> Action:
        return self._run(ctx, target, "install", (target.package,))

    def update(self, ctx: "Context", target: Target) -> Action:
        names = explicit_names(user_gems(ctx)) if is_bulk(target) else (target.package,)
        return self._run(ctx, target, "update", names)

    def bulk_update(self, ctx: "Context", names: Sequence[str], skip: Sequence[str]) -> List[Step]:
        """``gem update --user-install NAME...`` (always by name: a bare ``gem update`` reaches system gems)."""
        gem = _gem(ctx)
        picked = tuple(dict.fromkeys(n for n in names if n))
        argv = ("update", "--user-install") + picked
        if not gem or not picked or not batch_args_safe(gem, argv):
            return []
        return [Step(argv=(gem,) + argv, label="gem " + " ".join(argv), timeout=_UPDATE_TIMEOUT)]

    def remove(self, ctx: "Context", target: Target) -> Action:
        return self._run(ctx, target, "remove", (target.package,))

    def owns(self, ctx: "Context", path: str) -> Optional[Ownership]:
        root = user_dir(ctx)
        if root is None or not path_inside(real_path(path), real_path(str(root))):
            return None
        wanted = os.path.normcase(os.path.normpath(path))
        for found in user_gems(ctx).values():
            if any(os.path.normcase(os.path.normpath(c)) == wanted for c in found.commands):
                return Ownership(self.name, found.name, "exact")
        rest = Path(os.path.relpath(real_path(path), real_path(str(root)))).parts
        if len(rest) >= 2 and rest[0] == "gems":
            match = _SPEC.match(rest[1] + ".gemspec")
            if match and match.group(1) in user_gems(ctx):
                return Ownership(self.name, match.group(1), "exact")
        return None

    def inventory(self, ctx: "Context") -> Iterable[PackageRecord]:
        gems = user_gems(ctx)
        explicit = set(explicit_names(gems))
        return tuple(PackageRecord(self.name, g.name, g.version, "user", g.name in explicit, g.commands)
                     for g in sorted(gems.values()))

    def extras(self, ctx: "Context") -> Iterable[PackageRecord]:
        """Gems installed on request only; their dependencies come along with ``gem update``."""
        return tuple(r for r in self.inventory(ctx) if r.explicit)

    def _run(self, ctx: "Context", target: Target, op: str, names: Tuple[str, ...]) -> Action:
        gem = _gem(ctx)
        if not gem:
            return empty_action(target, op, "gem is not on PATH.")
        verb = {"install": "install", "update": "update", "remove": "uninstall"}[op]
        scope = ("--user-install",) if op != "remove" else ("--user-install", "--executables")
        argv = (verb,) + scope + names
        if not names or not batch_args_safe(gem, argv):
            return empty_action(target, op, "No user gems to " + verb + ".")
        step = Step(argv=(gem,) + argv, label="gem " + " ".join(argv), timeout=_UPDATE_TIMEOUT)
        return Action(tool=target.package, op=op, channel=self.name, steps=(step,))
