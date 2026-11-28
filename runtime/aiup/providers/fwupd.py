"""Firmware updates through fwupd, reported only (design doc sections 6.3 and 6.8).

Channel ``fwupd``, Linux only. ``fwupdmgr get-updates --json`` says which
devices have a firmware update; ``aiup check`` and a plain run show the
count. aiup never installs firmware: a firmware update can need a reboot
or AC power, and a failed one can leave a device unusable, so you start it
yourself with ``fwupdmgr update``. The lane can be ``report`` or ``off``,
never ``auto``.
"""

from __future__ import annotations

import json
from typing import TYPE_CHECKING, List, Optional

from aiup.model import Action, Installed, Latest, Target
from aiup.providers.base import Provider, ReadMemo
from aiup.providers.script import empty_action, read_command, version_token, which

if TYPE_CHECKING:
    from aiup.engine.context import Context

INSTALL_HINT = "aiup only reports firmware updates. Install them with: fwupdmgr update"
_READ_TIMEOUT = 60.0
_READ_MAX = 4 * 1024 * 1024
_MEMO = ReadMemo(ttl=300.0)


def _fwupdmgr(ctx: "Context") -> Optional[str]:
    return which(ctx, "fwupdmgr")


def pending_devices(ctx: "Context") -> Optional[List[str]]:
    """Names of devices with a firmware update, or None when fwupd did not answer.

    ``get-updates`` exits non-zero when nothing is waiting on some fwupd
    versions, so the JSON is read whatever the exit status.
    """
    tool = _fwupdmgr(ctx)
    if not tool:
        return None

    def read() -> Optional[List[str]]:
        try:
            result = ctx.run_read((tool, "get-updates", "--json"), _READ_TIMEOUT, _READ_MAX)
        except (OSError, ValueError):
            return None
        text = getattr(result, "stdout", "") or ""
        try:
            data = json.loads(text) if text.strip() else None
        except ValueError:
            data = None
        if not isinstance(data, dict):
            return [] if getattr(result, "ok", False) else None
        names: List[str] = []
        for device in data.get("Devices") or ():
            if isinstance(device, dict) and device.get("Releases"):
                name = device.get("Name")
                names.append(name if isinstance(name, str) and name else "a device")
        return names
    return _MEMO.get("updates:" + tool, read)


def fwupd_version(ctx: "Context") -> str:
    tool = _fwupdmgr(ctx)
    if not tool:
        return ""
    return _MEMO.get("version:" + tool, lambda: version_token(read_command(ctx, (tool, "--version")) or ""))


class FwupdProvider(Provider):
    """Firmware updates from fwupd (LVFS). Reported, never installed."""

    name = "fwupd"
    oses = frozenset({"linux"})
    scope = "system"
    lane = "main"
    exclusive = False
    targeted_update = True
    bulk_only = True
    report_only = True
    bulk_label = "firmware"

    def available(self, ctx: "Context") -> bool:
        return _fwupdmgr(ctx) is not None

    def forget(self) -> None:
        _MEMO.forget()

    def bulk_installed(self, ctx: "Context") -> Optional[Installed]:
        """fwupd itself stands for the firmware it watches; its version is what a row shows."""
        if not self.available(ctx):
            return None
        return Installed(fwupd_version(ctx) or "installed", None, "system", self.name)

    def installed(self, ctx: "Context", target: Target) -> Optional[Installed]:
        return self.bulk_installed(ctx)

    def latest(self, ctx: "Context", target: Target, timeout: float) -> Latest:
        devices = pending_devices(ctx)
        if devices is None:
            return Latest("", self.name, "fwupd did not answer")
        if not devices:
            return Latest(fwupd_version(ctx) or "installed", self.name)
        shown = ", ".join(sorted(set(devices))[:3]) + (" and more" if len(set(devices)) > 3 else "")
        count = len(devices)
        return Latest("", self.name, "{} firmware update{} waiting ({}). {}".format(
            count, "s are" if count != 1 else " is", shown, INSTALL_HINT), pending=True)

    def install(self, ctx: "Context", target: Target) -> Action:
        return empty_action(target, "install", INSTALL_HINT, "skipped")

    def update(self, ctx: "Context", target: Target) -> Action:
        return empty_action(target, "update", INSTALL_HINT, "skipped")

    def remove(self, ctx: "Context", target: Target) -> Action:
        return empty_action(target, "remove", "aiup does not remove firmware.", "skipped")
