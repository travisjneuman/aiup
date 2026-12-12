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

def _compact_ps(script: str) -> str:
    """Drop blank lines, comments and leading indentation to keep -EncodedCommand compact."""
    lines: List[str] = []
    for raw in script.splitlines():
        stripped = raw.strip()
        if not stripped or stripped.startswith("#"):
            continue
        lines.append(stripped)
    return "\n".join(lines) + "\n"


_INSTALL = _compact_ps(r"""
$ad=-2147024891
function Invoke-WuaInstall{
param([string]$Log='',[string]$Ex='',[switch]$Fb,[switch]$Chk)
$ErrorActionPreference='Stop';$ProgressPreference='SilentlyContinue'
$u8=New-Object Text.UTF8Encoding $false;$ad=-2147024891
function L($m){if($Log){[IO.File]::AppendAllText($Log,$m+"`r`n",$u8)}else{[Console]::Out.WriteLine($m)}}
function D($e){for(;$e;$e=$e.InnerException){if($e -is [UnauthorizedAccessException] -or $e.HResult -eq $ad -or $e.Message -match '0x80070005|E_ACCESSDENIED|Access is denied'){return $true}};$false}
$c=1
try{
$s=New-Object -ComObject Microsoft.Update.Session;$s.ClientApplicationID='aiup'
$sr=$s.CreateUpdateSearcher().Search("IsInstalled=0 and IsHidden=0 and Type='Software'")
if($sr.ResultCode -ne 2){throw "WUA search failed: $($sr.ResultCode)"}
$ups=$sr.Updates
if(!$ups.Count){$c=10}else{
$uc={New-Object -ComObject Microsoft.Update.UpdateColl};$el=& $uc;$dl=& $uc;$sk=@()
foreach($u in $ups){if($u.InstallationBehavior.CanRequestUserInput -or !$u.EulaAccepted){$sk+=$u.Title;continue};[void]$el.Add($u);if(!$u.IsDownloaded){[void]$dl.Add($u)}}
$sm='Skipped update (input/EULA): '
if(!$el.Count){foreach($t in $sk){L ($sm+$t)};$c=11}
elseif($Chk){$c=99}
else{
$in=$s.CreateUpdateInstaller()
foreach($t in $sk){L ($sm+$t)}
$fail=$reb=$blk=$den=$false;$ok=0
$in.AllowSourcePrompts=$false;$in.ForceQuiet=$true
if($in.RebootRequiredBeforeInstallation){$c=12}else{
if($dl.Count){
L "Downloading $($dl.Count) updates."
$dr=$s.CreateUpdateDownloader();$dr.Updates=$dl;$drR=$dr.Download()
if($Fb -and $drR.HResult -eq $ad){$den=$true}else{$fail=$drR.ResultCode -ne 2}
}
if(!$den){foreach($u in $el){
if(!$u.IsDownloaded){$fail=$true;L "Download failed: $($u.Title)";continue}
if($in.RebootRequiredBeforeInstallation){$blk=$true;$reb=$true;break}
$b=& $uc;[void]$b.Add($u);$in.Updates=$b;L "Installing $($u.Title)"
try{
$r=$in.Install()
if($Fb -and !$ok -and $r.HResult -eq $ad){$den=$true;break}
$reb=$reb -or $r.RebootRequired
if($r.ResultCode -eq 2){$ok++}else{$fail=$true;L "Install result $($r.ResultCode), HRESULT $($r.HResult)."}
}catch{if($Fb -and !$ok -and (D $_.Exception)){$den=$true;break};$fail=$true;L $_.Exception.Message}
}}
if($den){$c=$ad}else{
L "Installed $ok updates."
if($blk){L 'Remaining updates need a restart.'}
if($fail -and $reb){$c=3011}elseif($fail){$c=1}elseif($blk -and !$ok){$c=12}elseif($reb){$c=3010}else{$c=0}
}}}}
}catch{if(($Fb -or $Chk) -and (D $_.Exception)){$c=$ad}else{L $_.Exception.Message;$c=1}}
finally{if($Ex){try{[IO.File]::WriteAllText($Ex,[string]$c,$u8)}catch{}}}
return [int]$c
}
if($env:SSH_CONNECTION -or $env:SSH_CLIENT){$rc=Invoke-WuaInstall -Chk;if($rc -ne 99 -and $rc -ne $ad){exit $rc}}
else{$rc=Invoke-WuaInstall -Fb;if($rc -ne $ad){exit $rc}}
$tn='aiup-wua-'+[Guid]::NewGuid().ToString('N')
$wd=Join-Path $(if($env:ProgramData){$env:ProgramData}else{'C:\ProgramData'}) $tn
$sp="$wd\run.ps1";$lp="$wd\wua.log";$ep="$wd\exit.txt"
$u8=New-Object Text.UTF8Encoding $false;$reg=$mk=$false;$tc=1;$script:ln=0
function TP($p){Test-Path -LiteralPath $p}
function FL($p){if(!(TP $p)){return};$fs=$rd=$null;try{$fs=New-Object IO.FileStream($p,'Open','Read','ReadWrite');$rd=New-Object IO.StreamReader($fs,$u8);$i=0;while($null -ne ($l=$rd.ReadLine())){if($i -ge $script:ln){$l;$script:ln++};$i++}}catch{}finally{if($rd){$rd.Dispose()};if($fs){$fs.Dispose()}}}
try{
$acl=New-Object Security.AccessControl.DirectorySecurity
$acl.SetSecurityDescriptorSddlForm('D:P(A;OICI;FA;;;S-1-5-18)(A;OICI;FA;;;S-1-5-32-544)')
if(TP $wd){throw 'Work folder already exists'}
[void][IO.Directory]::CreateDirectory($wd,$acl);$mk=$true
[IO.File]::WriteAllText($sp,${function:Invoke-WuaInstall}.ToString(),$u8)
$px=Join-Path ([Environment]::SystemDirectory) 'WindowsPowerShell\v1.0\powershell.exe'
$ta="-NoProfile -NonInteractive -ExecutionPolicy Bypass -File `"$sp`" -Log `"$lp`" -Ex `"$ep`""
$act=New-ScheduledTaskAction -Execute $px -Argument $ta
$pr=New-ScheduledTaskPrincipal -UserId 'NT AUTHORITY\SYSTEM' -LogonType ServiceAccount -RunLevel Highest
$cf=New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit (New-TimeSpan -Seconds 3500)
Register-ScheduledTask -TaskName $tn -Action $act -Principal $pr -Settings $cf -Force|Out-Null;$reg=$true
Start-ScheduledTask $tn
$t0=($w=[DateTime]::UtcNow).AddSeconds(30);$t1=$w.AddSeconds(3480);$st=$to=$false
while($true){
FL $lp
$tk=Get-ScheduledTask $tn;$ti=Get-ScheduledTaskInfo $tn;$rn=$tk.State -eq 'Running'
if($rn -or (TP $ep) -or $ti.LastRunTime.Year -ge 2000){$st=$true}
if($st -and !$rn){break}
$w=[DateTime]::UtcNow
if(!$st -and $w -gt $t0){$to=$true;'WUA task did not start.';break}
if($w -gt $t1){$to=$true;'WUA task timed out.';break}
Start-Sleep 1
}
FL $lp
if($to){$tc=1}elseif(TP $ep){
$rw=([IO.File]::ReadAllText($ep,$u8)).Trim();$pv=0
if([int]::TryParse($rw,[ref]$pv)){$tc=$pv}else{"Bad WUA exit code: $rw";$tc=1}
}else{
$lr=[uint32](Get-ScheduledTaskInfo $tn).LastTaskResult
('WUA task exited without code (0x{0:X8}).' -f $lr);$tc=1
}
}finally{
if($reg){try{if((Get-ScheduledTask $tn -EA 0).State -eq 'Running'){Stop-ScheduledTask $tn -EA 0;Start-Sleep -Milliseconds 500};Unregister-ScheduledTask $tn -Confirm:$false -EA 0}catch{}}
if($mk -and (TP $wd)){try{Remove-Item -LiteralPath $wd -Recurse -Force -EA 0}catch{}}
}
exit $tc
""")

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
