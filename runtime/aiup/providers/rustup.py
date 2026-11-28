"""rustup toolchains (design doc sections 6.3 and 6.8).

Inventory is ``rustup toolchain list``; each toolchain's version comes from
its own ``rustc --version``. ``rustup check`` tells which toolchains have an
update. Updates are ``rustup update NAME``, or ``rustup update`` for several.

rustup updates itself during ``rustup update`` when rustup-init installed it
in your home folder. When rustup lives outside your home folder, a system
package manager owns it, so aiup passes ``--no-self-update`` and leaves
rustup itself to ``aiup system``.
"""

from __future__ import annotations

import os
import re
from pathlib import Path
from typing import TYPE_CHECKING, Dict, Iterable, List, Mapping, Optional, Sequence, Tuple

from aiup.model import Action, Installed, Latest, Ownership, PackageRecord, Step, Target
from aiup.providers.base import Provider, ReadMemo, is_bulk
from aiup.providers.script import (
    ALL_OSES, empty_action, env_dir, home, is_windows, path_inside, read_command, real_path, version_token, which,
)

if TYPE_CHECKING:
    from aiup.engine.context import Context

# The package name that stands for rustup itself (detection's rustup proxies).
SELF = "rustup"
_CHECK_TIMEOUT = 60.0
_UPDATE_TIMEOUT = 30 * 60.0
_CHECK_LINE = re.compile(r"^(\S+) - (Update available|Up to date)\s*:\s*(\S+)(?:[^>]*->\s*(\S+))?")
_DATE = re.compile(r"\d{4}-\d{2}-\d{2}")
_MEMO = ReadMemo()


def cargo_home(ctx: "Context") -> Path:
    return env_dir(ctx, "CARGO_HOME", home(ctx) / ".cargo")


def rustup_home(ctx: "Context") -> Path:
    return env_dir(ctx, "RUSTUP_HOME", home(ctx) / ".rustup")


def rustup_path(ctx: "Context") -> Optional[str]:
    return which(ctx, "rustup") or which(ctx, "rustup", str(cargo_home(ctx) / "bin"))


def distro_rustup(ctx: "Context", rustup: str) -> bool:
    """True when rustup is outside the home folder, so a system package manager owns it."""
    return not path_inside(real_path(rustup), real_path(str(home(ctx))))


def toolchains(ctx: "Context") -> Tuple[str, ...]:
    """Installed toolchain names, from ``rustup toolchain list``."""
    rustup = rustup_path(ctx)
    if not rustup:
        return ()

    def read() -> Tuple[str, ...]:
        out = read_command(ctx, (rustup, "toolchain", "list")) or ""
        names = [line.split()[0] for line in out.splitlines() if line.strip()]
        # Skip "no installed toolchains" and any heading or rule line.
        return tuple(n for n in names if n and n not in ("no", "installed") and n[0] not in "(-")
    return _MEMO.get("toolchains:" + rustup, read)


def toolchain_dir(ctx: "Context", name: str) -> Path:
    return rustup_home(ctx) / "toolchains" / name


def toolchain_version(ctx: "Context", name: str) -> str:
    """The version of one toolchain's own rustc ("" when unreadable)."""
    folder = toolchain_dir(ctx, name)
    rustc = folder / "bin" / ("rustc.exe" if is_windows(ctx) else "rustc")
    if not rustc.is_file():
        return ""

    def read() -> str:
        return version_token(read_command(ctx, (str(rustc), "--version")) or "")
    return _MEMO.get("version:" + str(rustc), read)


def check_rows(ctx: "Context") -> Optional[Dict[str, Latest]]:
    """``rustup check`` as toolchain -> Latest, or None when it did not answer.

    A nightly keeps its version number from day to day, so an update with
    the same number reads as pending, with the new build's date.
    """
    rustup = rustup_path(ctx)
    if not rustup:
        return None

    def read() -> Optional[Dict[str, Latest]]:
        out = read_command(ctx, (rustup, "check"), timeout=_CHECK_TIMEOUT)
        if out is None:
            return None
        rows: Dict[str, Latest] = {}
        for line in out.splitlines():
            found = _CHECK_LINE.match(line.strip())
            if not found or found.group(1) == SELF:
                continue
            name, state = found.group(1), found.group(2)
            current = version_token(found.group(3)) or found.group(3)   # the same reading as rustc --version
            newer = version_token(found.group(4) or "") or (found.group(4) or "")
            if state == "Up to date":
                rows[name] = Latest(current, "rustup")
            elif newer and newer != current:
                rows[name] = Latest(newer, "rustup")
            else:
                dates = _DATE.findall(line)
                when = " ({})".format(dates[-1]) if dates else ""
                rows[name] = Latest("", "rustup", "a newer {} build is out{}".format(name, when), pending=True)
        return rows
    return _MEMO.get("check:" + rustup, read)


class RustupProvider(Provider):
    """Rust toolchains that rustup installed."""

    name = "rustup"
    oses = ALL_OSES
    scope = "user"
    lane = "rust"
    exclusive = False
    targeted_update = True
    bulk_label = "toolchains"

    def available(self, ctx: "Context") -> bool:
        return rustup_path(ctx) is not None

    def forget(self) -> None:
        _MEMO.forget()

    def installed(self, ctx: "Context", target: Target) -> Optional[Installed]:
        if is_bulk(target) or target.package == SELF:
            return self.bulk_installed(ctx)
        if target.package not in toolchains(ctx):
            return None
        return Installed(toolchain_version(ctx, target.package), str(toolchain_dir(ctx, target.package)),
                         "user", self.name)

    def outdated(self, ctx: "Context") -> Mapping[str, Latest]:
        return check_rows(ctx) or {}

    def latest(self, ctx: "Context", target: Target, timeout: float) -> Latest:
        if is_bulk(target) or target.package == SELF:
            return Latest("", "rustup", "aiup reads each toolchain on its own")
        rows = check_rows(ctx)
        if rows is None:
            return Latest("", "rustup", "rustup check did not answer")
        return rows.get(target.package) or Latest("", "rustup", "rustup check did not list " + target.package)

    def install(self, ctx: "Context", target: Target) -> Action:
        rustup = rustup_path(ctx)
        if not rustup:
            return empty_action(target, "install", "rustup is not on PATH.")
        step = Step(argv=(rustup, "toolchain", "install", target.package),
                    label="rustup toolchain install " + target.package, timeout=_UPDATE_TIMEOUT)
        return Action(tool=target.package, op="install", channel=self.name, steps=(step,))

    def update(self, ctx: "Context", target: Target) -> Action:
        rustup = rustup_path(ctx)
        if not rustup:
            return empty_action(target, "update", "rustup is not on PATH.")
        names = () if is_bulk(target) or target.package == SELF else (target.package,)
        return Action(tool=target.package, op="update", channel=self.name, steps=(self._step(ctx, rustup, names),))

    def bulk_update(self, ctx: "Context", names: Sequence[str], skip: Sequence[str]) -> List[Step]:
        """``rustup update`` for every toolchain, or for the named ones when some are held back."""
        rustup = rustup_path(ctx)
        if not rustup or not names:
            return []
        return [self._step(ctx, rustup, () if not skip else tuple(dict.fromkeys(names)))]

    def remove(self, ctx: "Context", target: Target) -> Action:
        return empty_action(target, "remove", "aiup leaves toolchains to rustup. Remove one with: "
                            "rustup toolchain uninstall " + target.package)

    def owns(self, ctx: "Context", path: str) -> Optional[Ownership]:
        resolved = real_path(path)
        root = real_path(str(rustup_home(ctx) / "toolchains"))
        if path_inside(resolved, root) and os.path.normcase(resolved) != os.path.normcase(root):
            name = Path(os.path.relpath(resolved, root)).parts[0]
            return Ownership(self.name, name, "exact")
        bin_dir = str(cargo_home(ctx) / "bin")
        if path_inside(path, bin_dir) and rustup_path(ctx):
            base = os.path.basename(path).lower()
            if base.endswith(".exe"):
                base = base[:-4]
            if base in ("rustc", "cargo", "rustup", "rustdoc", "rustfmt", "cargo-fmt", "cargo-clippy",
                        "clippy-driver", "rust-analyzer", "rust-gdb", "rust-lldb", "cargo-miri"):
                return Ownership(self.name, SELF, "exact")
        return None

    def inventory(self, ctx: "Context") -> Iterable[PackageRecord]:
        return tuple(PackageRecord(self.name, name, toolchain_version(ctx, name), "user", True,
                                   (str(toolchain_dir(ctx, name)),))
                     for name in toolchains(ctx))

    def _step(self, ctx: "Context", rustup: str, names: Tuple[str, ...]) -> Step:
        argv: Tuple[str, ...] = (rustup, "update") + names
        if distro_rustup(ctx, rustup):
            argv += ("--no-self-update",)
        return Step(argv=argv, label=" ".join(("rustup",) + argv[1:]), timeout=_UPDATE_TIMEOUT)
