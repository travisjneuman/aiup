"""Windows software updates through the built-in Windows Update Agent."""

from __future__ import annotations

from typing import TYPE_CHECKING, List, Optional, Tuple

from aiup.model import Action, Step
from aiup.providers._win import (WINDOWS, is_windows, powershell_argv, powershell_env,
                                 powershell_json, windows_powershell)
from aiup.providers.base import Provider
from aiup.redact import redact

if TYPE_CHECKING:
    from aiup.engine.context import Context

STEP_TIMEOUT = 3600.0
SEARCH_TIMEOUT = 120.0
REBOOT_NOTE = "Windows Update requires a restart."

_SEARCH = """
$session = New-Object -ComObject Microsoft.Update.Session
$session.ClientApplicationID = 'aiup'
$searcher = $session.CreateUpdateSearcher()
$search = $searcher.Search("IsInstalled=0 and IsHidden=0 and Type='Software'")
if ($search.ResultCode -ne 2) { throw "Windows Update search did not complete: $($search.ResultCode)" }
$updates = $search.Updates
"""

_LIST = _SEARCH + """
$titles = @(foreach ($update in $updates) { $update.Title })
ConvertTo-Json -InputObject @{ updates = $titles } -Compress
"""

_INSTALL = _SEARCH + """
if ($updates.Count -eq 0) { exit 10 }
$eligible = New-Object -ComObject Microsoft.Update.UpdateColl
$downloads = New-Object -ComObject Microsoft.Update.UpdateColl
foreach ($update in $updates) {
    if ($update.InstallationBehavior.CanRequestUserInput -or -not $update.EulaAccepted) {
        Write-Output "Skipped an update that needs user input or license approval: $($update.Title)"
        continue
    }
    [void]$eligible.Add($update)
    if (-not $update.IsDownloaded) { [void]$downloads.Add($update) }
}
if ($eligible.Count -eq 0) { exit 11 }

$failed = $false
$reboot = $false
$blocked = $false
$applied = 0
$installer = $session.CreateUpdateInstaller()
$installer.AllowSourcePrompts = $false
$installer.ForceQuiet = $true
if ($installer.RebootRequiredBeforeInstallation) { exit 12 }
if ($downloads.Count -gt 0) {
    Write-Output "Downloading $($downloads.Count) Windows updates."
    $downloader = $session.CreateUpdateDownloader()
    $downloader.Updates = $downloads
    $download = $downloader.Download()
    $failed = $download.ResultCode -ne 2
}
foreach ($update in $eligible) {
    if (-not $update.IsDownloaded) {
        $failed = $true
        Write-Output "Download did not finish: $($update.Title)"
        continue
    }
    if ($installer.RebootRequiredBeforeInstallation) {
        $blocked = $true
        $reboot = $true
        break
    }
    # One update at a time also supports updates that need exclusive installation.
    $batch = New-Object -ComObject Microsoft.Update.UpdateColl
    [void]$batch.Add($update)
    $installer.Updates = $batch
    Write-Output "Installing $($update.Title)"
    try {
        $result = $installer.Install()
        $reboot = $reboot -or $result.RebootRequired
        if ($result.ResultCode -eq 2) {
            $applied++
        } else {
            $failed = $true
            Write-Output "Install result $($result.ResultCode), HRESULT $($result.HResult)."
        }
    } catch {
        $failed = $true
        Write-Output $_.Exception.Message
    }
}
Write-Output "Installed $applied Windows updates."
if ($blocked) { Write-Output 'The remaining updates are waiting for a restart.' }
if ($failed -and $reboot) { exit 3011 }
if ($failed) { exit 1 }
if ($blocked -and $applied -eq 0) { exit 12 }
if ($reboot) { exit 3010 }
exit 0
"""

_REBOOT = """
$info = New-Object -ComObject Microsoft.Update.SystemInfo
ConvertTo-Json -InputObject @{ reboot = [bool]$info.RebootRequired } -Compress
"""


class WindowsUpdateProvider(Provider):
    """Search the configured Windows Update source and apply eligible software updates."""

    name = "windows-update"
    oses = WINDOWS
    scope = "system"
    lane = "system"
    exclusive = True

    def available(self, ctx: "Context") -> bool:
        return is_windows(ctx) and windows_powershell() is not None

    def system_upgrade(self, ctx: "Context") -> Optional[Action]:
        exe = windows_powershell() if is_windows(ctx) else None
        if exe is None:
            return None
        step = Step(argv=powershell_argv(exe, _INSTALL), label="Install Windows updates",
                    privilege="elevated-required", env=powershell_env(exe), timeout=STEP_TIMEOUT,
                    ok_codes=(0, 3010))
        return Action(tool="system", op="update", channel=self.name, steps=(step,))

    def pending_system_updates(self, ctx: "Context") -> Tuple[Optional[List[Tuple[str, str, str]]], str]:
        exe = windows_powershell()
        if exe is None:
            return None, "Windows PowerShell was not found."
        value, error = powershell_json(ctx, exe, _LIST, timeout=SEARCH_TIMEOUT)
        titles = value.get("updates") if isinstance(value, dict) else None
        if not isinstance(titles, list):
            return None, "Windows Update could not list pending updates." + (" " + redact(error) if error else "")
        return ([(title, "", "") for title in titles if isinstance(title, str) and title],
                "Updates that need user input or license approval are skipped during installation.")

    def reboot_status(self, ctx: "Context") -> Tuple[Optional[bool], str, Tuple[str, ...]]:
        exe = windows_powershell()
        if exe is not None:
            value, _ = powershell_json(ctx, exe, _REBOOT, timeout=30.0)
            flag = value.get("reboot") if isinstance(value, dict) else None
            if isinstance(flag, bool):
                return flag, "Windows Update requires a restart" if flag else "", ()
        return None, "Windows Update could not report whether a restart is needed", ()

    def explain_exit(self, op: str, code: Optional[int]) -> Optional[Tuple[str, str]]:
        return {
            10: ("skipped", "No Windows software updates are waiting."),
            11: ("deferred", "Windows updates need user input or license approval."),
            12: ("deferred", REBOOT_NOTE + " Remaining updates can run after the restart."),
            3010: ("ok", REBOOT_NOTE),
            3011: ("failed", REBOOT_NOTE),
        }.get(code)
