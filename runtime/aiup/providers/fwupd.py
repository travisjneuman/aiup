"""Read and apply Linux firmware updates using the configured fwupd remotes."""

from __future__ import annotations

import json
from typing import TYPE_CHECKING, List, Optional, Tuple

from aiup.model import Action, Installed, Latest, Step, Target
from aiup.providers.base import Provider, ReadMemo
from aiup.providers.script import empty_action, read_command, version_token, which

if TYPE_CHECKING:
    from aiup.engine.context import Context

_READ_TIMEOUT = 60.0
_READ_MAX = 4 * 1024 * 1024
_UPDATE_TIMEOUT = 3600.0
_NOTHING_TO_DO = 2
_REBOOT_STATES = (1, 4, "pending", "needs-reboot")  # FwupdUpdateState values in JSON
_NO_PROMPTS = ("--no-remote-check", "--no-unreported-check")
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
            return [] if result.returncode == _NOTHING_TO_DO else None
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
    """Firmware updates from fwupd, which may finish applying on the next boot."""

    name = "fwupd"
    oses = frozenset({"linux"})
    scope = "system"
    lane = "main"
    exclusive = False
    targeted_update = True
    bulk_only = True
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
        return Latest("", self.name, "{} firmware update{} waiting ({}).".format(
            count, "s are" if count != 1 else " is", shown), pending=True)

    def install(self, ctx: "Context", target: Target) -> Action:
        return empty_action(target, "install", "aiup only updates firmware on existing devices.", "skipped")

    def metadata_refresh(self, ctx: "Context") -> Optional[Action]:
        tool = _fwupdmgr(ctx)
        if tool is None:
            return None
        # fwupdmgr skips remotes with fresh metadata unless --force is used.
        step = Step((tool, "refresh") + _NO_PROMPTS, "fwupdmgr refresh", privilege="sudo",
                    timeout=_READ_TIMEOUT, ok_codes=(0, _NOTHING_TO_DO))
        return Action(self.name, "update", self.name, (step,))

    def update(self, ctx: "Context", target: Target) -> Action:
        tool = _fwupdmgr(ctx)
        if tool is None:
            return empty_action(target, "update", "fwupdmgr was not found.", "skipped")
        step = Step((tool, "update", "-y", "--no-reboot-check", "--no-metadata-check") + _NO_PROMPTS,
                    "fwupdmgr update", privilege="sudo", timeout=_UPDATE_TIMEOUT,
                    ok_codes=(0, _NOTHING_TO_DO))
        return Action(target.package, "update", self.name, (step,))

    def reboot_status(self, ctx: "Context") -> Optional[Tuple[Optional[bool], str, Tuple[str, ...]]]:
        tool = _fwupdmgr(ctx)
        if tool is None:
            return None
        checked = True
        for command in ("get-devices", "get-history"):
            result = ctx.run_read((tool, command, "--json"), _READ_TIMEOUT, _READ_MAX)
            if result.returncode == _NOTHING_TO_DO:
                continue
            try:
                data = json.loads(result.stdout)
            except ValueError:
                data = None
            devices = data.get("Devices") if isinstance(data, dict) else None
            if not isinstance(devices, list):
                checked = False
                continue
            if any(isinstance(device, dict) and device.get("UpdateState") in _REBOOT_STATES
                   for device in devices):
                return True, "fwupd has firmware waiting to apply at the next boot", ()
        if checked:
            return False, "", ()
        return None, "fwupd could not report whether firmware is waiting for a reboot", ()

    def remove(self, ctx: "Context", target: Target) -> Action:
        return empty_action(target, "remove", "aiup does not remove firmware.", "skipped")
