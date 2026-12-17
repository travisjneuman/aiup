# Windows | aiup

aiup on Windows is a single native Rust binary (`aiup.exe`) for 64-bit Windows. It reads the same built-in catalog as macOS and Linux, with Windows install targets from `catalog/platforms.tsv`. `aiup help` lists all commands.

You do not need Python or `fzf` to install or run aiup.

## What you need

- 64-bit Windows (`x86_64`; Windows 11 ARM64 installs the `x86_64` build for x64 emulation unless a native ARM64 release asset is published).
- Windows PowerShell 5.1 or PowerShell 7 to run the installer.
- An Ed25519 verifier: OpenSSL 3 (on PATH or from Git for Windows) or a compatible Windows OpenSSH Client (`ssh-keygen -Y verify`, OpenSSH 8.1 or newer).
- HTTPS access to [GitHub Releases](https://github.com/travisjneuman/aiup/releases).

## Install

```powershell
irm https://raw.githubusercontent.com/travisjneuman/aiup/main/windows/install-aiup.ps1 | iex
```

This works under the default execution policy because nothing runs from a local script file.

The installer:

1. Checks that the machine is 64-bit Windows and validates the install directory (default `%LOCALAPPDATA%\Programs\aiup\bin`).
2. Fetches `release-v2.json` over HTTPS (TLS 1.2+) and pins all downloads to that release's immutable `/releases/download/v<version>/` URL.
3. Downloads `SHA256SUMS` and the matching signature (`SHA256SUMS.sig` when OpenSSL 3 is available, including Git for Windows OpenSSL, or `SHA256SUMS.sshsig` in the `aiup` namespace when using compatible Windows OpenSSH `ssh-keygen -Y verify`) and verifies the Ed25519 signature against the pinned public key. Older releases published before `SHA256SUMS.sshsig` require OpenSSL 3 to verify `SHA256SUMS.sig`.
4. Verifies the SHA-256 of `release-v2.json` and the Windows ZIP archive against the signed `SHA256SUMS`.
5. Checks that the ZIP contains only one safe `aiup.exe` entry, extracts it within a 64 MiB limit to a staging file beside the destination, and runs `aiup.exe version` on the staged binary before replacing `aiup.exe`.
6. Refuses to overwrite an unrecognized non-aiup `aiup.exe` or symbolic link, removes only verified retired v1 shims (`aiup.ps1`, `aiup.cmd`, `aiup`) and the v1 launcher while leaving unrelated files in place, and runs `aiup setup-path` unless `AIUP_NO_MODIFY_PATH=1`.

Environment variables:

| Variable | What it does |
| --- | --- |
| `AIUP_LOCAL_BIN=C:\path\to\bin` | Install `aiup.exe` into this directory instead of `%LOCALAPPDATA%\Programs\aiup\bin`. |
| `AIUP_NO_MODIFY_PATH=1` | Leave User PATH unchanged. |
| `AIUP_RELEASE_BASE=https://...` | Override the HTTPS release download base URL. |

## PATH

Unless `AIUP_NO_MODIFY_PATH=1` is set, the installer runs `aiup setup-path` to add the install folder to your user PATH (`Path` under `HKCU\Environment`), broadcasts the environment change, and updates `$env:Path` in the current PowerShell window.

The window you installed from can run `aiup` right away. Open a new terminal anywhere else. Programs that were already open keep their old PATH until you restart them.

## Migrating from aiup v1

The v1 installer flags `-AllUsers` and `-Uninstall` were removed in v2. Running the v2 installer automatically removes verified v1 user shims (`aiup.cmd`, `aiup.ps1`, `aiup`) in the install folder and the retired `%LOCALAPPDATA%\Programs\aiup\launcher\aiup_launcher.py` file. Unrelated files are left in place.

If you previously installed aiup v1 with `-AllUsers` under `%ProgramFiles%\aiup\bin`, Windows always puts Machine PATH ahead of User PATH, so those old v1 shims will shadow your new user install. The installer checks for `%ProgramFiles%\aiup\bin` and warns you. Remove the old all-users install from an elevated PowerShell:

```powershell
Remove-Item -Recurse -Force -LiteralPath "$env:ProgramFiles\aiup"
```

Then remove `%ProgramFiles%\aiup\bin` from the System (Machine) `Path` environment variable in System Properties (or `HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment`).

## Uninstall

Remove the binary and remove the install folder from your user `Path` (`HKCU\Environment`):

```powershell
$bin = if ($env:AIUP_LOCAL_BIN) { $env:AIUP_LOCAL_BIN } else { Join-Path $env:LOCALAPPDATA 'Programs\aiup\bin' }
Remove-Item -LiteralPath (Join-Path $bin 'aiup.exe') -Force
```

Your settings, history, and caches stay in place unless you remove them yourself:

```powershell
Remove-Item -Recurse -Force -LiteralPath (Join-Path $env:LOCALAPPDATA 'aiup')
```

Uninstalling aiup does not uninstall any tools aiup installed.

## System updates

A plain `aiup` runs the available system upgrades first, then updates installed catalog tools and enabled package lanes. The system pass includes `winget upgrade --all`, `choco upgrade all`, and Windows software updates through the built-in Windows Update Agent. Catalog tools covered by a full upgrade are rechecked afterward.

`aiup check` and `aiup plan` list pending updates. Use `aiup system [--yes]` to run just the system pass. Windows Update installation requires an already elevated session and skips updates that need interactive input or an unaccepted license. aiup reports when a reboot is needed and leaves the restart to you.

## Privileges

aiup runs as you and never elevates itself silently.

- Steps that may show a UAC prompt (winget packages that install for every account, and `winget upgrade --all`) run only from a terminal on your active desktop or when aiup already runs elevated. Over SSH, or with no terminal, they are reported as `deferred`.
- winget cannot run in some sessions, such as SSH on Windows Server. aiup then lists winget as unavailable and carries on with the other managers.
- Steps that need an elevated terminal, such as Chocolatey, Windows Update installation, and `tailscale update` for Tailscale's machine install, run only when aiup is already elevated. Otherwise they are reported as `deferred`.
- During a plain `aiup` run, the system pass follows `aiup settings system` (default `auto`). Use `report` to list pending updates or `ask` for one prompt in a terminal. Named tool runs stay scoped to the tools you choose.

aiup never stores a password and never uses `sudo` on Windows. A normal terminal is enough for everyday runs.

## Where state lives

| What | Where |
| --- | --- |
| Settings (`preferences.json`, `channels.tsv`, `recipes.conf`, `fleet-hosts`) | `%LOCALAPPDATA%\aiup\config` |
| Data and npm prefix | `%LOCALAPPDATA%\aiup\data` |
| Logs, fleet state, and run history | `%LOCALAPPDATA%\aiup\state` |
| Caches, HTTP ETags, and release notes | `%LOCALAPPDATA%\aiup\cache` |
| Runtime files | `%LOCALAPPDATA%\aiup\cache\run` |

`AIUP_STATE_DIR=C:\some\dir` puts all of them under that folder instead (`config`, `data`, `state`, `cache`, `run`). See [docs/privacy.md](../docs/privacy.md) for what each file holds.

## How aiup updates itself

Run `aiup self-update --check` to check for a newer signed release, or `aiup self-update` to install it. Self-update verifies the Ed25519 signature on `SHA256SUMS`, checks `release-v2.json` and the Windows ZIP SHA-256, extracts `aiup.exe` with size limits, and swaps the executable in place (renaming the running binary to `aiup.exe.old` and cleaning it up on the next run).

You can open the built-in catalog offline. Package managers and version checks use the network as needed.
