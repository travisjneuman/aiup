# Changelog

## 2027.01.01-01

- On Windows, `system:winget` now runs each package upgrade as its own isolated step with a 7-minute wall timeout, a 3-minute spinner-filtered idle watchdog, and a strict Job Object without breakaway escape. A hung installer (such as a silent NSIS prompt over SSH) stops cleanly and the rest of the host's winget upgrades continue instead of stalling the fleet or deferring every remaining package.
- When Windows blocks `winget` over SSH with `os error 1920`, aiup now marks `system:winget` deferred instead of failing the host, while preserving the saved coverage inventory. Local terminal 1920 errors still fail normally.
- On macOS, mutating Homebrew commands now set `HOMEBREW_FORCE_API_AUTO_UPDATE=1` (with a 60-second staleness window) and refresh third-party taps once per run, fixing false `unverified` warnings when Homebrew's local API cache is behind `formulae.brew.sh`.
- On macOS, `mas` upgrades now run with `HelperSudo` so `aiup fleet` inherits the local coordinator's sudo ticket instead of deferring App Store updates with a missing-terminal error.
- PyPI version checks now stream `/pypi/<pkg>/json` up to 16 MiB, extract `info.version` early as soon as the top-level `info` block closes, and cache a compact 30-byte JSON entry with the response ETag. Large packages such as `pymobiledevice3`, `uv`, and `ruff` no longer fail the 1 MiB response cap.
- Fleet TUI now shows a calm `Waiting` state (with paused local elapsed time) while the local coordinator waits at the `transport-last` barrier for remote hosts to finish before updating Tailscale. Fleet snapshots share `Arc` log buffers, wrap counting avoids per-frame `Vec<char>` allocations, and `attach` forwards validated spool lines directly without redundant re-encoding.
- Engine and provider efficiency: HTTP disk cache now short-circuits fresh TTL hits with per-URL singleflight coalescing and non-fsync atomic cache writes; Homebrew API parsing uses streaming typed structs in `spawn_blocking` (cutting peak macOS RSS by ~150 to 250 MiB); `which()` short-circuits on the first hit; read-only subprocesses skip `combined` buffer duplication; HTTP check workers decouple from slow CLI permits; post-update coverage reuses inventory memoization; cache cleanup runs concurrently for touched managers only; `apt-get` upgrades batch into one command; and VS Code, Go, npm provenance, and Linux system probes run in parallel.

## 2026.12.31-01

- On macOS and Linux, aiup links verified npm commands into your local bin directory without replacing existing files. It cleans up its own links when a command goes away. On Windows, it appends the npm directory to your user PATH. Restart your terminal. An older copy can still come first.
- aiup now tries to turn off Vercel CLI and Kiro CLI telemetry and Homebrew analytics on [supported channels](docs/privacy.md#telemetry-in-other-tools). It also applies the Cua Driver opt-out when you switch channels.
- `aiup history --latest [TOOL]` shows the newest matching run. History now flags failed and interrupted runs that could look complete.
- After an SSH disconnect, fleet requests the latest history on v1 hosts and falls back to full history when the host doesn't support `--latest`. `aiup fleet status` labels the host's latest history separately when it can't reattach.
- `aiup coverage` and `aiup doctor --fix` reuse inventory within each command. Duplicate reports include separate copies installed through npm.
- For tools that need npm install scripts, aiup asks npm 11.19 and newer in the 11 series to stop if its preflight finds an unapproved script. npm 12 blocks unapproved scripts when they would run. The notice that aiup's list took precedence over `.npmrc` no longer marks an otherwise successful install with a warning.

## 2026.12.22-01

- New: `deskdive`, DeskDive from lymvista/DeskDive, under Agent helpers. It is an open-source desktop-control agent for any model, with a terminal console and an MCP server for coding agents. It drives your real mouse and keyboard and pauses when you move the mouse or press a key, so it is not a background tool. aiup runs DeskDive's official installer on macOS, Linux and Windows, which checks the release archive against its SHA256SUMS and changes no PATH, startup item or agent config. aiup does not run `deskdive connect`, which adds DeskDive to an agent's MCP config. DeskDive sends no usage telemetry, so there is nothing to switch off. aiup reads the newest version from DeskDive's GitHub releases.

## 2026.12.21-03

- New: `aiup settings updater TOOL PATH` updates a catalog tool with your own script. Use it when an update has to wait for running work or check something first. The script can report that it held the update, and aiup then marks the tool deferred with the reason. If the script goes missing, aiup defers the tool and leaves it alone. `aiup settings updater TOOL off` goes back to aiup's updater. The setting stays on this computer and is not exported.

## 2026.12.21-02

- On Apple silicon Macs, `aiup fleet` and other runs without a terminal no longer start a macOS update. It can ask for your Mac password on a prompt you can't see, and the rest of the Mac's updates waited up to two hours behind it. aiup now installs the other Apple updates, such as Command Line Tools, and marks the row deferred with where to install macOS. A plain `aiup` in a terminal still installs it.
- An Apple update that prints nothing for 30 minutes in a run without a terminal now stops, so the other updates can go on.
- When a Claude Code copy has updates turned off, aiup reports it as deferred. It used to say updated.
- On Omarchy, aiup skips the account launcher for Claude Code and updates the copy from Anthropic's installer.

## 2026.12.21-01

- New: `spannercg`, Google's SpannerCG code graph for coding agents, under MCP servers (npm `@google-cloud/spannercg`, command `spannercg`, Node 22.16 or newer). aiup installs and updates the command only. It does not run `spannercg install`, which writes MCP entries into every detected agent, and it does not create a Cloud Spanner instance (paid) or start a Spanner Omni container.

## 2026.12.18-03

- New: `cua-driver`, Cua Driver from trycua/cua, under Agent helpers. It lets agents use desktop apps in the background without taking over your mouse, as a CLI or an MCP server. macOS uses the Homebrew cask `cuadriver`; Linux and Windows use Cua's signed official installer. By default that installer connects Claude Code, Codex and Cursor to the driver, runs a self-test, edits shell PATH lines and, on Windows, registers an elevated logon task. aiup turns all of that off (`--no-connect --no-test --no-modify-path`, Windows `-NoAutoStart -NoConnect -NoTest`). After every install or update aiup also runs `cua-driver telemetry disable`, because the driver sends usage telemetry until you opt out. aiup reads the newest version from the `@trycua/cua-driver` npm package published with each driver release.

## 2026.12.18-02

- agent-browser and agent-desktop now install with their own postinstall script allowed, so their native binary is linked instead of running through the Node launcher.

## 2026.12.18-01

- New: `agent-browser-chrome` keeps the Chrome for Testing build that agent-browser drives current on macOS, Linux and Windows. aiup compares it with Google's Chrome for Testing Stable release and runs `agent-browser install` when it is behind. agent-browser picks a cached Chrome folder by name, so `chrome-159.0.8154.59` would beat `chrome-159.0.8154.112`. After an update, aiup points each agent-browser config that names an older build (`~/.agent-browser/config.json` and the `config.json` beside an `agent-browser*` profile folder) at the newest build. Older builds stay on disk so you can roll back. This replaces the earlier rule that aiup never runs the browser download step for agent-browser.
- New: `agent-desktop`, Vercel's CLI that lets agents read and use desktop apps through accessibility, under Agent helpers.
- New: `tripo-cli`, the Tripo 3D model CLI and MCP server, under Image and video AI. aiup installs the command only. Making models needs your own Tripo API key and paid credits.

## 2026.12.17-01

- The uv installer can follow Astral's redirect to `releases.astral.sh` on Linux and Windows. Planning an update no longer downloads the installer.
- On Windows, aiup gives Tailscale time to restart after an update and reads the version again. It runs the updater only once.
- If Windows blocks winget with error 1920, aiup reports the problem once in a bulk check. Packages it could not read stay marked as unknown.
- Fleet keeps update logs separate from read-only commands and reports when a detached worker stops before sending its result.
- Homebrew cleanup previews missing apps. You can remove a single stale cask receipt after aiup checks the recorded destinations and bundle IDs. Homebrew cleanup leaves personal files alone.
- Package managers share inventory reads. The catalog makes hidden selections visible before you act, and the fleet dashboard spends less time redrawing idle hosts.
- The installers verify signed release checksums before replacing aiup. The installation guides and website now cover the native binary on macOS, Linux, and Windows.

## 2026.12.12-01

- New: `aiup v2` is now a single native Rust binary (~3.4 MB stripped) replacing the legacy Bash, Python, and `fzf` stack across macOS, Linux, and Windows.
- New: built-in 120 FPS interactive catalog TUI (`ratatui` + `nucleo-matcher`) with zero external `fzf` dependency, plus a live multi-host `aiup fleet` TUI dashboard with per-host status and scrollable log drawer.
- New: Fleet v2 NDJSON event stream (`--events-jsonl`, `--run-id`, `aiup attach <run_id> --from-seq N --wait`), detached remote runs that survive SSH disconnects, exponential auto-reconnect, Tailscale-last coordinator barrier, `aiup fleet --only`/`--exclude`, `aiup fleet status`, and `aiup fleet tail`.
- New: in-process package and system readers (Homebrew JSON API + ETag cache, Cellar/Caskroom, XML + binary `Info.plist`, `/var/lib/pacman/local`, `/var/lib/dpkg/status`, `.crates2.json`, Go binary buildinfo, Windows Uninstall registry, and `libproc`/Toolhelp32 running-app checks).
- New: automatic interactive-prompt and stall killer on non-interactive runs, `aiup doctor --fix` for PATH shadows, `aiup doctor --sudo-setup` for least-privilege `/etc/sudoers.d/aiup`, `aiup settings sudo upfront|prompt|never`, and Ed25519-signed single-file `aiup self-update`.

## 2026.12.11-01

- New: `aiup` and `aiup fleet` now ask for `sudo` once up front in a local terminal and keep it alive in the background, instead of pausing mid-run for a hidden password prompt. Pass `--no-sudo` (or set `AIUP_NO_SUDO=1`) to skip sudo and put off privileged updates cleanly.
- Fixed (fleet): when a remote host drops SSH after connecting (for example during a Tailscale restart), `aiup fleet` no longer reports "could not connect over SSH". It waits and reconnects to check the finished run, streams remote output line by line without block buffering, and runs Tailscale updates last (including deferring local Tailscale until remote hosts finish).
- Fixed (Linux): `aiup settings aur` now defaults to `trust` (with `auto` accepted as an alias and `review` still available), and `system:aur` is skipped when no foreign or outdated AUR packages are installed. `pacman` runs the official repository upgrade first so AUR helpers run `-Sua` without repeating the repo sync.
- Fixed (Windows): Windows Update over SSH now runs through a temporary local `SYSTEM` Scheduled Task when `CreateUpdateInstaller` returns `0x80070005` (`E_ACCESSDENIED`), streams its log back, and removes the task and folder when done. Over SSH, `winget` leaves `Tailscale.Tailscale` for the final Tailscale step.
- Fixed: version comparison now orders single-letter post-release patches (`3.8 < 3.8a < 3.8b`) above the base release and strips distro epochs and packaging revisions (`-1`, `-2`) when comparing versions across channels.
- Fixed: bulk package lanes (`mise`, editor extensions) now verify real changes instead of reporting `unverified` or bad plural labels, unchanged tools covered by a system upgrade stay quiet unless `--show-unchanged` is set, partial system-upgrade failures no longer falsely defer already-current tools, `mas` checks `.app/Contents/Info.plist` when Spotlight lags, `hermes` uses a 3-minute idle timeout in non-interactive runs, `kimi` no longer triggers a phantom removal warning, benign `npm warn deprecated` lines no longer flag rows with `!`, and `pnpm` uses a single `.stamp` filename.

## 2026.11.28-05

- Fixed (Linux): on Omarchy, `omarchy update -y` without a terminal no longer hangs on the orphaned-package question. aiup sets `OMARCHY_UPDATE_LOGGED=1` so Omarchy skips its own terminal recorder; orphaned packages are listed and nothing is removed. aiup's run log keeps the output. In a terminal nothing changes.

## 2026.11.28-04

- New (Linux and Windows): Tailscale is a catalog tool. On Arch it updates through pacman, and on Debian, Ubuntu and Fedora through the `tailscale` package from Tailscale's own repository. On Windows aiup runs `tailscale update --yes` and finds `C:\Program Files\Tailscale\tailscale.exe` even when it isn't on PATH, as over SSH. That copy is installed for every account, so the update needs an elevated session; without one aiup puts it off with "Run from an elevated terminal" and never asks for approval. aiup never restarts tailscaled; Tailscale's updater does that itself. The latest version comes from pkgs.tailscale.com. On macOS Tailscale keeps updating through the `tailscale-app` Homebrew cask, now listed as a catalog tool.
- Fixed (Linux): `aiup system` without a terminal on Arch with yay or paru now upgrades the official repositories and puts off only the AUR review, as a plain `aiup` already did. Before, it put off the whole system upgrade with "needs a terminal".
- New (Linux): on Omarchy, whose pacman hook refuses a direct `pacman -Syu`, the system pass runs `omarchy update -y` in a login shell, in both a plain `aiup` and `aiup system`. It updates the official repositories and AUR packages in one pass, so aiup runs no second upgrade through pacman, yay or paru. Without a terminal it never reboots.

## 2026.11.28-03

- Changed: a plain `aiup` now covers everything on the computer, the system included. On Linux and Windows it runs each system package manager's full upgrade first (apt, dnf, zypper, pacman and the AUR helper, flatpak, snap, winget, Chocolatey), then catalog tools and package lanes. A tool the system upgrade already covered is checked again, not upgraded twice. `aiup only TOOL` and groups don't include the system upgrade. aiup never reboots or restarts services; the run ends with a line saying whether a reboot is needed.
- Changed: `aiup fleet` covers everything on every computer, because each one runs a plain `aiup`. `aiup fleet system` and `aiup fleet --system` are gone. `aiup system` still runs only the system part.
- Changed: `aiup settings system` defaults to `auto`. Set `ask` to be asked first in a terminal, or `report` to only list system updates. Without a terminal sudo never asks for a password; if it needs one, the system rows are put off with a note, and fleet says so for that computer.
- New (Windows): Windows Update installs through the built-in Windows Update Agent when aiup runs elevated. It never restarts Windows and says when a restart is needed.
- New (macOS): a plain `aiup` installs Apple software updates through `softwareupdate`, without restarting. A new major macOS version is listed but not installed. App Store apps now update by default (`aiup settings mas report` lists them only).
- Changed (Linux): firmware updates through fwupd now install by default. When one finishes at the next boot, aiup says so. `aiup settings extras fwupd report` lists them only.
- Changed: recipes are on by default. Each recipe still runs only after you approve it in a terminal.
- New: `aiup check` and `aiup plan` list pending system updates, and `--json` adds `system_updates`.

## 2026.11.28-02

- Fixed (Linux): `aiup system` on Debian, Ubuntu and Raspberry Pi OS runs `apt-get upgrade --with-new-pkgs`, so an update that needs a new package (a new kernel, for example) is installed and no longer kept back. It still removes nothing.

## 2026.11.28-01

- New: `aiup fleet system` runs `aiup system` on every computer, and `aiup fleet --system` runs a plain update and then `aiup system` on each one. Typing the command is the approval, so fleet sends `aiup system --yes`. sudo still runs as `sudo -n` and never prompts, and fleet never restarts anything. A row says "reboot needed" when a computer reports one. A computer with an older aiup shows "aiup too old for fleet system".
- New: `aiup system --yes` runs the system upgrade without its question. `aiup system` now ends with one line saying whether a reboot is needed, and which services want a restart, on Arch, Debian and Ubuntu, Fedora and openSUSE. aiup never reboots or restarts anything itself.
- New (Linux and Windows): a plain run covers packages you installed with npm, pnpm, bun, uv, pipx, cargo, go, gem, rustup, mise and editor extensions (VS Code, Cursor, Windsurf, VSCodium), plus Linuxbrew or Scoop as before. `aiup settings extras MANAGER auto|report|off` sets each lane: update, only list updates, or skip. Firmware through fwupd is listed on Linux and never installed. One manager's updates run together where it supports that.
- New (Linux and Windows): each command has one owner. When two managers install the same command, aiup updates the copy that runs first and `aiup attention` says which copy is covered twice or runs first.
- New: `aiup coverage --new` lists what turned up or went away since the last plain run, and a plain run prints one line when something new appeared.
- New: recipes cover a tool the catalog doesn't know, such as Pi-hole or a vendor CLI with its own updater. They live in one file you own, are off until `aiup settings recipes on`, run no shell, refuse hidden or direction-changing characters, need a yes in a terminal the first time and after every change, and are never exported or sent to other computers. `aiup recipe list|add ID|approve|path` manages them. `docs/recipes.md` has the format.
- New (macOS): App Store apps show up through `mas` when it is installed. The lane only lists updates until you run `aiup settings mas auto`; `off` skips it.
- Fixed: an update that reached the new version and then exited with an error (a restart step after the update, for example) is now counted as updated with a warning, and aiup no longer runs the tool's install script on top of it.
- Fixed: without a terminal (fleet, cron, SSH), aiup no longer falls back to a tool's install script, which can start a setup wizard that waits forever. The tool is put off with "Run aiup only TOOL in a terminal." With a terminal, the script runs in it.
- Fixed: install scripts and vendor updaters stop after 60 minutes, or 20 minutes without output when no terminal is attached, and everything they started stops with them.
- Fixed (Linux and Windows): pnpm installs in `$PNPM_HOME/bin` were reported missing when that folder wasn't on PATH. aiup now looks there and says how to add it.
- Fixed (Linux and Windows): removing old copies of a tool goes on after one fails, and never removes mise or asdf copies.
- Security: installer downloads must end on the catalog's host, its own site, or a short list of known download hosts. On Windows an elevated run keeps installers in a folder only administrators can write. Secrets in output (tokens, keys, passwords in URLs) are hidden in logs and fleet output.
- Security (fleet): SSH runs with no remote terminal, no connection sharing and no agent, X11 or port forwarding. Remote output is cleaned of control characters, lines are capped at 8 KiB, logs at 16 MiB, and a computer that prints more than 64 MiB is stopped. Logs are private to you. `aiup fleet discover` lists only computers owned by the same Tailscale user unless you add `--all-owners`.

## 2026.11.10-04

- Fixed (Linux and Windows): a tool that pip installed into a Python install or virtual environment (for example `C:\Python313\Scripts\yt-dlp.exe`) was treated as the tool's own release copy, so aiup ran `yt-dlp -U`, which refuses and says to use pip. aiup now leaves pip's copies alone, as it already did for copies that a distro, Homebrew, Scoop, Chocolatey or winget owns. A copy that another channel reports is still updated there.

## 2026.11.10-03

- Fixed (macOS): a plain `ssh HOST aiup` run, including every `aiup fleet` run, found no Homebrew because no login profile adds it to PATH. It stopped at the first Homebrew tool with "Homebrew required" plus two "unbound variable" errors. aiup now adds the usual Homebrew and per-user command folders to PATH for every command, as it already did for `aiup notify`, and no longer trips over an empty Homebrew list.

## 2026.11.10-02

- Fixed (Windows): `aiup fleet` and `aiup fleet discover` waited forever on every other computer. Windows `ssh.exe` printed its output and then never exited, because aiup read that output through a pipe. Each computer's output now goes straight to its log file, and aiup prints the log as it grows.

## 2026.11.10-01

- New: `aiup fleet` updates several computers from one. It runs aiup on this computer and on every computer in your fleet list at the same time, with each output line labelled by computer and a summary at the end. `aiup fleet check`, `plan`, `doctor`, `attention`, `resume`, `retry` and `version` run those commands everywhere, and `--dry-run`, `--force`, `--show-unchanged`, `--verbose` and `--refresh` pass through. It works the same on macOS, Linux and Windows.
- The fleet list is a local text file with one SSH host or alias per line, managed with `aiup fleet list`, `add` and `remove`. Other computers are reached with your own `ssh` in batch mode, so anything ssh can reach works and nothing new listens on the network. This computer always runs locally, even when the list names it, so one list can be shared by every computer.
- Optional: `aiup fleet discover` uses Tailscale, when it's installed, to find online tailnet computers that answer `aiup version` over SSH and offers to add them. `docs/fleet.md` has the details.

## 2026.11.03-05

- Docs and site: Linux and Windows have now run for real on Arch Linux, Windows 11 and Windows Server 2022, and the README, install, status, privacy and scripting docs, `llms.txt` and the site's page details say so. Other Linux distros and Windows versions are untried. The site title and description now name Linux and Windows.

## 2026.11.03-04

- Fixed (macOS): with the Bash that ships with macOS (3.2), `aiup list` stopped with a "bad substitution" error while it built the inventory. This hit commands run where Homebrew's newer Bash is not first on PATH, such as one-off ssh commands. The script now keeps that Python helper in its own function, which Bash 3.2 reads fine.

## 2026.11.03-03

- Fixed (macOS): `aiup list` and other catalog-wide commands could fail with "Too many open files" once the catalog passed 256 entries. macOS starts shells with a limit of 256 open files, and the built-in Bash 3.2 kept one open per catalog entry in the Homebrew index pass. That pass now opens none, and aiup raises its own soft limit toward 4096 (within the hard limit) at start.

## 2026.11.03-02

- New: aiup for Linux and Windows. Both run a new Python runtime (Python 3.9 or newer, standard library only) that reads the same catalog as macOS and drives fzf 0.73 or newer for `aiup list`. Without fzf, or without a terminal, `aiup list` prints a plain table. macOS keeps the Bash runtime it has today. Linux and Windows support is new, and first real runs are in progress.
- Linux install: `curl -fsSL https://raw.githubusercontent.com/travisjneuman/aiup/main/linux/install-aiup | sh`. It puts `aiup` in `~/.local/bin` and adds that folder to your shell startup files. Add `-s -- --system` to also link `/usr/local/bin/aiup` through a visible sudo, for systems where commands run over ssh read no startup file. `linux/README.md` has the details.
- Windows install: `irm https://raw.githubusercontent.com/travisjneuman/aiup/main/windows/install-aiup.ps1 | iex` in PowerShell. It finds a real Python (never the Microsoft Store alias), adds `aiup` to your user Path, and never elevates itself. `-AllUsers` installs for every account from an elevated terminal, and `-Uninstall` removes it. `windows/README.md` has the details.
- Linux managers: pacman with an AUR helper (paru or yay), apt, dnf, zypper, flatpak, snap, nix and Homebrew on Linux. Windows managers: winget, Scoop, Chocolatey and Microsoft Store apps. Cross-platform: npm, pnpm, bun, uv, pipx, cargo, go and each tool's own installer. aiup uses sudo only for system package managers, always where you can see it, and never stores or pipes a password. On Windows it never elevates silently.
- The installed launcher on all three systems runs the commit named in `macos/release`. Linux and Windows download the files listed in `runtime/FILES` and check each one's size and SHA-256 before they use it.
- Catalog: 40 new entries and 6 removed, from 259 to 293. New: Agent of Empires, AionUi, Basic Memory, BMAD Method, CLI Agent Orchestrator, ccstatusline, Colima, DeepChat, Dev Containers CLI, FastMCP, Freebuff, garak, Gas Town, Goose desktop, Happy, herdr, Inspect, Kaku, Kubernetes MCP Server, Lima, Marker, Grafana MCP, microsandbox, nono, OpenChamber, OpenWork, Orca, Paseo, Podman, Podman Desktop, Positron, Rio, Ruflo, Serena, Supacode, Tabby, Terraform MCP Server, ttok, VSCodium and Zellij.
- Two new categories. Agent orchestrators (`orchestrators`) holds the tools that run several coding agents side by side, such as Claude Squad, Conductor, Agent Deck and Worktrunk. Community coding agents (`community-agents`) holds the open-source and independent agents, such as Aider, Goose, OpenCode, Pi and Cline. Coding agents keeps the agents that companies make and ship, such as Claude Code, Codex, Copilot CLI and Cursor's `agent`.
- Removed: OpenClaw, GSD 2, n8n, Chrome DevTools MCP, Code Puppy and AnythingLLM. Each one installs Playwright or Puppeteer, directly or through a package it depends on, and aiup never installs a browser runtime. That replaces the 2026.11.03-01 note that Chrome DevTools MCP stays. A copy installed by an earlier version is not removed automatically.
- Hermes: every install from aiup now passes the vendor's own opt-out (`--skip-browser`, or `-SkipBrowser` on Windows), so its installer no longer downloads Chromium. The installer records the choice. A copy installed before this keeps its browser.
- Worktrunk has no Windows target. Its `wt` command collides with Windows Terminal.
- `aiup export` now includes packages you installed yourself that no catalog tool covers on Linux and Windows too, winget included.
- On Linux and Windows, `aiup --version` prints the version, the same as `aiup version`.
- GitHub issue templates ask which system you use and where aiup came from on Linux and Windows.

## 2026.11.03-01

- `aiup help` now describes `resume` and `retry` the way they work: both use each tool's newest saved result, `retry` also picks up cancelled tools and may install a missing one, and `resume` never installs.
- Detected commands: a few helpers that only existed on my own machines no longer get special rows. They show up like any other detected command.
- Docs and site: the offline fallback, the security update model and the release pointer are described correctly, and counts say 259 entries.
- Catalog: Playwright CLI and Playwright MCP are gone, from 261 to 259 entries. I don't use or recommend Playwright anymore, so aiup no longer installs, updates or suggests either one. A copy installed by an earlier version is not removed automatically. agent-browser, Browser Use and Chrome DevTools MCP stay. The review rules now exclude Playwright and anything that pulls it in.

## 2026.10.23-01

- A Homebrew cask upgrade that asks for your password through sudo no longer looks stuck. The progress line used to redraw every few seconds and wipe sudo's `Password:` prompt, so a run could wait for a password nobody could see (tailscale-app did this). Now, while any sudo runs under aiup (from any updater, the parallel npm and uv updates included), the line reads "sudo password:" and stays put until sudo is done. Type your password and press Return, as usual.

## 2026.10.14-05

- New: `aiup channel --policy newest|keep|brew` sets one install channel rule for every tool. `newest` (the default) installs each tool from the channel that ships its releases first. `keep` updates each tool from wherever it is installed now and never moves or removes a copy; new installs use the default. `brew` uses Homebrew wherever it has the tool, and the next run moves those tools and removes each old copy once the Homebrew one is in place. A pick made with `aiup channel TOOL` always wins, and `aiup channel TOOL default` hands the tool back to the policy. Under `keep` or `brew`, picking a tool's default channel by name now holds it there.
- New: the `aiup check` and `aiup` reports end with "Newer on another channel" when a tool's channel trails another one, for example "codex · npm has 0.163.0, Homebrew has 0.162.1 · aiup channel codex npm". It is a hint only. Tools with a pick, and tools under the `brew` policy, are left out.
- `aiup channel` now shows the policy and marks your picks with `+`, and `aiup channel TOOL` says why a tool uses the channel it does.

## 2026.10.14-04

- An npm tool update no longer gets a "Setup scripts need review" warning just because your `.npmrc` has its own `allow-scripts` line. npm prints a notice that aiup's reviewed list replaces that line for the one install, and aiup read the notice as a warning. Scripts npm actually holds back are still named in the report.

## 2026.10.14-03

- aiup.neuman.dev: the footer no longer shows the tool count. The repository link now ends with a GitHub icon in the aiup colors, so it reads as a link to GitHub. `scripts/sync-public-docs` no longer writes a count onto the page.

## 2026.10.14-02

- New website video, 32 seconds. It now shows both halves of aiup: run `aiup` and it updates every tool it finds plus your Homebrew packages (a Terminal window prints the report from a real update run), and run `aiup list` to browse, search and switch tools. The tool and category counts are rounded down to "260+" and "20+" so the video stays true as the catalog grows.
- aiup.neuman.dev: the video moved into the main column and plays on load, muted, with controls. It does not loop. The TUI GIF sits small under the logo. `_headers` now allows `autoplay=(self)`.

## 2026.10.14-01

- Website video: aiup.neuman.dev has a 21.5 second video about aiup, made from the real screenshots with its own music. Only its poster loads with the page; it plays when you press play. `scripts/brag/film.py` renders it, and its README has the scene plan.
- New social cards: the Open Graph image and the GitHub social preview now show the logo and "Your tool stack. One list." next to the real list screenshot. `scripts/build-social-cards` makes them. They have no tool count, so they stay accurate as the catalog grows. The old SVG card sources are in `site/brand/source/archive/`.
- `scripts/capture-media` moved to `scripts/archive/` and is no longer used. `scripts/capture-terminal-media` replaces it: `capture` opens a real Terminal window against the public capture fixture and saves each state, and `assemble` builds the GIF and stills and updates the capture manifest.

- Catalog: 130 new entries, from 131 to 261, in two passes. The first 87 include coding agents (Muse Code, MiniMax Code, CodeBuddy Code, Codewhale, Deep Agents Code, Forge Code, VT Code, jcode, gptme, Code Puppy, Command Code, Nanocoder, Codebuff), agent helpers (ccusage, Claude Squad, Claude Code Router, skills, Spec Kit, OpenSpec, Beads, Backlog.md, rulesync), MCP tools, sandboxes (Sandbox Runtime, Apple container, OrbStack), AI browsers (Dia, Comet, BrowserOS), Trae, CodeBuddy IDE, kitty, tmux, local model servers, 16 voice and dictation tools, Comfy Desktop, LTX Desktop, mflux, GIMP, Cap, Docling, Pandoc, Supabase CLI and Vercel CLI. Each one installs from Homebrew, npm or uv and had a release in the last three months. The full list, with what was held back and why, is in `docs/catalog-review-2026-10-14.md`.
- The second 43 come from Homebrew taps run by each tool's publisher and a second round of research. Agent helpers: cq, Agent Deck, git-gtr, Worktrunk, APM, Peekaboo, CodexBar and CodeRabbit CLI. MCP tools: ToolHive CLI, mcpd, MCPorter, GitHub MCP Server, MCP Toolbox, MCP Publisher, Playwright MCP and Chrome DevTools MCP. Sandboxes: Docker Sandboxes, Daytona, E2B, OpenShell, Lume and ArcBox. Local models: vLLM Metal, oMLX, Splash, mlx-serve, Foundry Local, llama-swap and Cactus. Local AI apps: MLX-Serve, NVIDIA PAIR, Unsloth Studio and Bionic. Also Delta, Docker Agent, Oracle, RTK, promptfoo, Android CLI, and Poe under Chat.
- Browser tools: agent-browser, Browser Use and Playwright CLI under AI browsers. aiup installs only their command and never runs their browser download step (`agent-browser install`, `browser-use install`).
- Install channels: a tool can now install from Homebrew, npm, PyPI (uv) or its own installer. Each tool defaults to the official channel that gets new releases first, because Homebrew often trails by hours to a day. `aiup channel` lists the tools with more than one channel, `aiup channel TOOL` shows each channel's package and latest version, and `aiup channel TOOL brew|npm|uv|vendor|default` picks one. The next `aiup only TOOL` installs from the new channel and then removes the old copy; settings stay. Choices are kept in `channels.tsv`.
- Seventeen tools moved from a Homebrew formula to npm or PyPI by default: Kimi, OpenClaw, MCP Inspector, mise, Repomix, ccusage, Claude Code Router, OpenSpec, Backlog.md, mcp-remote, mcpc and ast-grep to npm, and the Hugging Face CLI, gptme, mcp-proxy, Rapid-MLX and Pocket TTS to PyPI. Homebrew stays available for each with `aiup channel TOOL brew`. llm, RamaLama, yt-dlp and Bun stay on Homebrew, with uv or npm as the alternate.
- OpenCode 2: aiup installs OpenCode with the v2 installer. The first run removes a Homebrew or npm copy, since 1.x and 2 cannot share the `opencode` command. Later runs use `opencode upgrade` and fall back to the installer.
- Homebrew taps: when a tool needs a tap that is missing, aiup asks before it adds and trusts it (`brew tap`, `brew trust --tap`). A tap you already added counts as your approval. Taps in repositories not named `homebrew-*` (oMLX, vLLM Metal, mlx-serve) are added from their GitHub address.
- A tap-qualified formula such as `stacklok/tap/thv` is now seen as installed, and installs and upgrades pass `--formula` when a name is both a formula and a cask.
- Eight new categories: Agent helpers (`agent-tools`), MCP tools (`mcp`), Sandboxes (`sandboxes`), AI browsers (`browsers`), Local AI apps (`local-apps`), Voice and dictation (`voice`), Image and video AI (`image-gen`) and Media tools (`media-tools`). Desktop model apps moved out of `local-ai`, and dictation, image generation and command-line media tools moved out of `media`. Old category ids keep working.
- `aiup list` has a new look. Headings show a plain name (Voice and dictation, Creative apps), a ten-cell bar in the category color for how much is installed, and `N of T installed`. Each row starts with a state mark: `●` installed, `◐` on disk, `○` not installed, `◇` detected, `◆` manual update. Installed rows are bright and the rest are dimmed. Catalog, Homebrew, detected and Updates rows share one column layout, and Updates rows read `installed → available`. The picker has a rounded `aiup` frame, an inline match count and a `❯` prompt; your own `FZF_DEFAULT_OPTS` colors still win.
- Search matches category names, so `voice` or `sandbox` lists a whole group, and each hit ends with the name of its category. The category preview shows its name and description. More search aliases: `ccr`, `cs`, `bd`, `sg`, `mkvmerge`, `flux`, `docker` and others.
- `catalog --json` gives each category a `name`, the heading `aiup list` shows. The README table and `docs/catalog.md` show it next to the id.
- `gemini` is now marked sunset: Homebrew deprecated the `gemini-cli` formula, and Google moved personal accounts to Antigravity CLI. Installed copies still update; a new install from the list asks first.
- Labels: Cursor's CLI is listed under its current `agent` command, Amp no longer names Sourcegraph, ChatGPT notes it includes Codex, and the "(Homebrew cask)" and "(media utility)" tags are gone.
- `kitty` and `tmux` left the Homebrew recommended list now that they are catalog entries.
- Hermes installs from Nous Research's own address, which serves the same installer file as the GitHub copy.
- New GIF and screenshots, captured in a real macOS Terminal window at 100 by 30 cells against the public capture fixture. They show the new list layout. `docs/media/README.md` says how they were made.
- Removed the 12 `scripts/test-*` self-check scripts. Nothing ran them, and parts no longer matched how aiup works. `scripts/fixtures` stays, because media capture uses it.
- Ctrl-C during an update now stops the running brew, npm or installer command instead of leaving it running after aiup exits. aiup finishes nothing else, prints the results, records the interrupted tool as `cancelled` and the tools not reached as pending, and exits with status 130. `aiup resume` picks them up.
- `aiup resume` and `aiup retry` look at each tool's newest result across all retained runs, so a later `aiup only <tool>` run no longer hides a tool an earlier run deferred or failed.
- A version that went down (Homebrew repointed openssl@3 from 3.6.5 to 3.5.9) is reported as `downgraded` in red and listed in `aiup attention`, instead of `updated`.
- Results: apps that updated themselves are hidden with the other current tools. Warnings get their own line ("2 tools need a look") instead of a count mixed into the results. The Next line suggests `aiup resume` only when something is unfinished and `aiup attention` only when something needs a look. The progress line shows `[12/120] tool · 45s elapsed`, and is off with `NO_COLOR`.
- Fewer false warnings: only lines that start with a warning or error count, so words like "error" in `brew update` formula descriptions no longer flag a tool. Homebrew's "not linked because another version is already linked" note is ignored.
- Faster runs: the runtime and catalog are revalidated before a change only when either file changed on disk, Homebrew's installed lists are reread only when its Cellar or Caskroom changed, and exclusions and holds are read once per run instead of once per tool (about 250 Python starts on a full run).
- Antigravity: aiup no longer downloads the official installer on every run when `agy` already works. The installer refuses to touch an existing `agy`, which updates itself.
- Faster Homebrew updates: before the first Homebrew upgrade, aiup downloads every outdated formula and cask it is about to upgrade in one `brew fetch`, so Homebrew downloads them in parallel and each upgrade reuses its download. Open apps, self-updated apps, and held or excluded tools are left out. Upgrades still run one tool at a time. `AIUP_BREW_PREFETCH=0` turns this off. The open-app check for those casks uses one `brew info` call instead of one per cask, and an installed package no longer triggers a tap lookup before its upgrade.
- Cleanup after a run: aiup clears Homebrew's old versions and downloaded installers, npm's package cache and debug logs, and uv's cache, skipping any cache another brew, npm or uv process is using. The results end with how much space came back. `AIUP_CLEANUP_CACHES=0` keeps the caches.
- Vendor installers (Claude Code, OpenCode, Hermes, Grok, Warp, Aider, Goose, Cursor, Amp, Droid, uv and others) are downloaded over HTTPS only, to a private file, checked to be non-empty, and then run. Before, the installer was piped straight into a login shell, so a download that failed partway could run a partial script or count as a success.
- `aiup remove` names the settings, sessions and history folders it would take away, with their sizes, and moves them to Trash instead of deleting them. `aiup remove <tool>` asks before moving that data and exits with status 1 when cancelled or when a removal fails.
- App cleanup (`aiup cleanup di:app:...`) ignores a bundle id or app name that could point outside `~/Library`, such as one containing `/` or `..`.
- Public text no longer uses em dashes, including the catalog labels.
- `~/.zshrc` is written only when aiup's PATH block actually changes, through a temporary file and an atomic rename that keeps the file's permissions and follows a symlinked `.zshrc`. `--dry-run` no longer touches it.
- `aiup notify`: a read-only check that shows a macOS notification when updates are ready ("3 updates ready: codex, gemini and wrangler. Run aiup to install them.") and prints the same as one line. It notifies again only when the list changes (`--always` notifies every time). aiup schedules nothing itself; `docs/notify.md` has a cron line and a launchd agent you can add yourself.
- `aiup check` ends with a "What's new" section: each tool with an update gets its release title and first lines from the project's GitHub release, with a link. `aiup plan` now runs the same read-only check first, gives each tool with an update its own card with its release notes, and groups the rest as up to date. Release notes are looked up once per version without a GitHub login and kept in `release-notes/`; `AIUP_RELEASE_NOTES=0` turns the lookups off.
- `--json` prints a run's or `aiup check`'s results as JSON on stdout (schemas `aiup-run-v1` and `aiup-check-v1`), with progress on stderr. Exit status is 0 when everything worked, 1 when something failed, 2 for a mistyped command and 130 after Ctrl-C.
- A mistyped command or option now gets one line ("aiup: unknown command 'chek'. Run aiup help.") and exit status 2, instead of the whole help page.
- npm and uv tools update beside the Homebrew upgrades. Plain npm tools (such as pnpm, Wrangler and Remotion) and uv tools run in two background lanes, one tool at a time each, while Homebrew upgrades run one at a time as before. The log and the results stay in the usual order. Tools with their own updater still run one at a time. Node and uv update first, so the lanes use the new versions, and a lane is not started while the run still has to upgrade Node (for npm), uv or a Python (for uv), or a Homebrew formula they need, such as icu4c or openssl. `AIUP_PARALLEL=0` runs everything one at a time.
- npm provenance check: when the installed version of an npm tool was published with a provenance record and the new version was not, aiup explains what that means, names who published each version, links the release page and asks before it installs (`[y/N]`). Without a terminal it leaves the tool as it is and says to run `aiup only <tool>`. `AIUP_NPM_PROVENANCE_CHECK=0` turns this off.
- npm install scripts: on npm 11.19 and newer, aiup lets through only the install scripts each tool needs (for example esbuild and workerd for Wrangler). Held-back scripts that were reviewed as not needed (`@google/genai`, `protobufjs`) no longer produce a warning.
- Homebrew attestations: when the GitHub CLI is installed and signed in, aiup has Homebrew check each bottle's signed build attestation (`HOMEBREW_VERIFY_ATTESTATIONS`). Without `gh` or a sign-in aiup leaves it off, so Homebrew never tries to install `gh` or fail on a missing login. `AIUP_BREW_ATTESTATIONS=0` turns it off.
- Previous versions are removed: after a run aiup deletes the older Claude Code and Cursor Agent versions their installers keep, and Antigravity's `agy.*.old` copies. A version that is still open in a running program is removed on the next run. The launcher no longer keeps the previous aiup release; it keeps the current one plus anything less than a day old (an open picker may still use it).
- pnpm's shared package store is pruned once a day after a run (`pnpm store prune`), never while pnpm is running. It removes only packages no project uses.
- `aiup export [FILE]` saves your catalog tools, the Homebrew formulae you installed yourself, your Homebrew apps and your preferences as JSON. `aiup import FILE` shows what that adds on this Mac, asks once, then installs the missing tools and adds the preferences. `--dry-run` shows the plan only.
- `aiup logs` opens in a pager (`less`) when the output is a terminal. `AIUP_NO_PAGER=1` or a pipe prints it straight through.
- `aiup remove cursor` also removes Cursor Agent's `agent` command link and its versions folder, but only when that link points into Cursor Agent's own folder.

## 2026.09.29-06

- Faster start of every run and `aiup plan`: Homebrew's formula and cask lists are read in parallel with its installed-app metadata instead of one after another, and npm's global prefix is remembered until npm, its config files or its prefix variables change (saves starting npm, about 0.2 s).
- `aiup check` and the installed-version read at the start of a run use half the Mac's cores (2 to 6 workers; `AIUP_CHECK_WORKERS` overrides) instead of two.
- During a run, Homebrew's installed lists are reread only when a tool's update actually changed Homebrew's install directories, and tools that stayed current, were deferred or were cancelled reuse the version read at the start instead of being probed again.
- The interactive list reads versions from Homebrew only for Homebrew rows it has no version for yet.
- Picker: moving the cursor shows a cached "available" version straight from the cache without starting the Bash runtime. A background version check reloads the rows only when they changed, so a scrolled list keeps its position.
- Picker rows show a fixed-width `installed`, `on disk` or `not installed` state instead of a truncated state and action; the action is in the preview and on enter.
- Press `?` in the picker for every key; the header now points to it. If the picker's session has ended, the preview says so and how to reopen it, instead of staying blank.
- `aiup help` is grouped (Everyday, After a run, Understand a tool, Preferences, Cleanup, Lists and data, Options) and describes the release-pinned launcher correctly.
- `aiup explain` names a tool's package in its own manager's terms (Formula, Cask, uv package or npm package); Homebrew and uv targets are no longer shown as npm packages.
- After an npm install, a note names the packages whose install scripts npm 11.19+ held back by default, instead of a generic "setup scripts need review" warning.
- `aiup list --plain` prints the Homebrew and detected legends only with `--verbose`.
- Internal: removed fallback label, docs, kind and install-method tables that duplicated the manifest; the manifest is the single source for every entry.

## 2026.09.29-05

- Catalog review: the catalog now carries only maintained software. Removed as archived, unmaintained or inactive: mods, Continue CLI, OpenHands CLI, Open Interpreter, aichat, GPT4All, DiffusionBee, Upscayl and SoX (replaced by the maintained SoX NG). aiup does not remove installed copies. `docs/catalog-research.md` lists the reasons.
- 39 new entries, each checked for a release in the last three months: coding agents Devin CLI, Auggie, Junie, Letta Code and Qoder CLI; the Claude and Codex ACP adapters; MCP Inspector and mise; the Devin (formerly Windsurf), Kiro and JetBrains Air editors; Conductor, Emdash, Superset, Amp, Factory and Antigravity workspace apps; Gemini, Cherry Studio, Msty Studio, BoltAI, Chatbox and LobeHub chat apps; LocalAI, RamaLama, Osaurus, mlx-vlm, the Hugging Face CLI and Open WebUI; WhisperKit, Handy, VoiceInk, Wispr Flow, Stability Matrix, Mochi Diffusion and SoX NG; Repomix and MarkItDown.
- pnpm and Wrangler now install from their official npm packages, which publish before Homebrew's formulae. Once the npm copy is installed and runs, aiup removes the older Homebrew formula so one current copy remains (Homebrew declines if another formula depends on it).
- whisper.cpp follows Homebrew's rename of its formula from `whisper-cpp` to `whisper.cpp`.
- uv tools are detected from uv's own tool receipts, so a uv tool's version and install method are read without running it. Open WebUI installs with Python 3.12, which it requires; MarkItDown installs with its documented file-format extras.
- Health (`GOOD`/`WARN`/`BROKEN`) is now judged for every catalog entry, not only the original set. Apps, and tools without a command of their own, are now judged by their manager, not by a PATH command.
- The npm-channel "already current" check reads the registry's small latest-version document instead of running `npm view`.
- Kiro CLI is found by its `kiro-cli` command. Recommended Homebrew extras no longer list tools the catalog already manages.

## 2026.09.29-04

- Live release sources: `aiup check` and the picker's update preview compare every tool with the source it actually installs from. Tools outside Homebrew use their vendor's release channel (Claude Code honors your `autoUpdatesChannel`; Grok its release channel; Antigravity, Warp, Cursor, Amp and Droid their official updater endpoints), the npm registry or PyPI; Hermes compares the checkout's commit with upstream `main`; npm compares with the npm bundled in Homebrew's current Node. All of them are fetched concurrently in one pass and cached.
- Fix: npm-packaged tools such as Codex were often reported unverified on a cold npm cache, because `npm view` writes the full package history to disk (16 MB for Codex) and the provider's 1 MB file-size limit stopped it. aiup now reads the registry's small latest-version document.
- Homebrew freshness: before a check or preview, aiup refreshes Homebrew's package metadata when it is older than 15 minutes (one to three seconds), so "current" means current now. `HOMEBREW_NO_AUTO_UPDATE` is respected.
- Update candidates now match everywhere: auto-updating casks are included (and compared with the installed app), unversioned `:latest` casks are not, so they no longer reinstall on every run.
- Safety: an update run waits up to 60 seconds for Homebrew metadata (`AIUP_RUN_PROVIDER_TIMEOUT`); if an app cask's metadata still cannot be read, its upgrade is deferred instead of run unchecked.
- Declining a switch to Homebrew is now reported as `cancelled`, not `updated`; `aiup resume` asks again about cancelled and deferred switches.
- Versions order dev < alpha < beta < rc < release < post.
- Reliability: provider checks no longer clear the picker's interrupt handling; an interrupted Screenpipe update detaches its disk image, removes its download and restores the previous app; hidden temporaries left by interrupted commands are swept after an hour; the version cache holds up to 512 tools.
- Goose and Aider record the install method actually used.
- Clearer notes for checks that could not be confirmed: a normal run still updates the tool.

## 2026.09.29-03

- Published releases: the launcher now runs the release named by a one-line pointer on `main` (`macos/release`, `<version> <commit>`) and fetches the runtime and catalog at exactly that commit. Files addressed by commit never change, so a public install can no longer pick up a half-finished state of `main`, and the runtime and catalog always match. An unchanged release starts without downloading anything.
- Offline fallback: if the release pointer cannot be fetched, or a new download fails validation, the launcher says why and runs the last validated release instead of stopping. The installed release is revalidated on every run and downloaded again if damaged. Only a first run with nothing installed needs the network.
- Launcher hardening: HTTPS-only downloads and redirects, bounded retries, an 8 MB size cap, interrupt traps that exit with the signal's status, best-effort retention that never stops a launch (it keeps the current and previous release plus anything under a day old, because an open picker may re-run it), and a sweep of stale hidden temporaries older than an hour.
- The installer uses the same HTTPS-only, bounded download and checks for the release-pointer launcher.
- Runs through a pre-release launcher print a once-a-day notice with the reinstall command.
- `scripts/publish-release` writes the pointer for the pushed `origin/main` and refuses a runtime/catalog version mismatch. The release process is in `CONTRIBUTING.md`.

## 2026.09.29-02

- An app cask whose app, Homebrew record and latest version all match is reported as `current`, not `current (self-updated)` (seen in dry runs for cmux, MacWhisper and Itsycal).

## 2026.09.29-01

- Self-updating Homebrew apps: for `auto_updates` casks and catalog app casks, aiup compares the installed app bundle (`CFBundleShortVersionString`, falling back to `CFBundleVersion`) with the cask version. When the app is already at or past Homebrew's version, aiup reports `current (self-updated)`, shows the real app version, and skips the Homebrew download, so an older build is never installed over a newer one. An older bundle still gets the Homebrew upgrade as the backstop.
- Never replace a running app bundle: when an app cask upgrade (including the adopt/replace path) would touch an open app, aiup reports `deferred` with "quit NAME" guidance instead of letting Homebrew quit it. `aiup resume` and `aiup retry` include deferred tools; `aiup attention` lists them. The Screenpipe updater uses the same exact-path running check.
- One shared version comparison handles different segment counts, pre-release and nightly tags, `_N` revisions and numeric cask `,build` suffixes. It is used by update checks, the Homebrew snapshot and the new cask gate.
- `aiup check`, `aiup plan`, `aiup explain`, list versions and the run report show self-updated and deferred states. `explain` shows Homebrew's install-time record and whether the app is open.
- Fix: available-version checks no longer ask npm about Homebrew or uv package names (for example `npm view claude` for the Claude app cask).
- Homebrew keeps an auto-updating cask's record at the version it installed; there is no supported command that reconciles the record without reinstalling. aiup leaves the record alone, displays the app's own version, and does not force a same-or-older reinstall.
- Screenpipe: after a successful activation, the previous code backup is discarded (it is redownloadable).

## 2026.09.04-10

- Add needs-attention, compact/full planning, ownership, duplicate review and first-run guidance commands with a shared responsive terminal presentation.
- Add automatic/review cleanup preference, Homebrew-ID exclusions and cleanup history for normal and explicit cleanups.
- Remember app bundle identities and protect moved/renamed matches from cleanup or reinstall.
- Persist pending work before updates; resume unfinished/failed tools from the latest inactive run.
- Show numbered progress and elapsed time; preserve plain output and existing picker behavior.
- Fix multiline manual-media counting on macOS awk and document catalog admission requirements.

## 2026.09.04-09

- Normal updates automatically finish Homebrew uninstall for confirmed externally removed apps and report `cleaned`, using the same rechecked cleanup contract as explicit cleanup.
- Preserve holds, exclusions, read-only commands, and dry-run behavior.

## 2026.09.04-08

- Add preview-first Homebrew reconciliation for app bundles removed externally: `aiup cleanup homebrew`, then `aiup cleanup bc:<name> --apply`.
- Recheck missing app destinations before normal Homebrew uninstall hooks; preserve ambiguous and partially present installations.
- Review legacy Node/npm/Corepack and archived Nativefier ownership; retain working installations pending an explicit removal decision.


## 2026.09.04-07

- Hide ordinary unchanged report rows by default; retain warnings and full saved history, with `--show-unchanged` for expanded output. Accept date and revision versions as valid evidence.
- Skip removed apps whose Homebrew receipts remain; preserve app data and receipts without implicit reinstall.
- Give Updates informational children for unavailable checks and an empty state; reflect expansion in its arrow.
- Use consistent category counts and plain-language names; correct the JavaScript-package subtotal.
- Add static command ownership, descriptions, version evidence, and guidance to inventory and both preview paths. Never execute unfamiliar commands for identification.

## 2026.09.04-06

- Fix default update/check scope to include installed Homebrew extras shown in the picker, with versions and outcomes in the combined report. Keep catalog aliases canonical and leave manual/detected-only software untouched.
- Read installed versions concurrently, avoid a redundant catalog scan, and reuse the current-run Homebrew snapshot for no-op packages. Preserve sequential mutations and authoritative preflight for actual updates.
- Support installed Homebrew identities in targeted checks/retries; resolve newer declarative catalog entries by their manifest IDs.
- Remove an undefined-variable branch in extra dependency resolution; derive its Homebrew prerequisite from its kind.

## 2026.09.04-05

- Expand to 101 managed tools with 15 reviewed media additions: Draw Things, Superwhisper, Buzz, OBS, Blender, LosslessCut, HandBrake, Shotcut, Kdenlive, Krita, Inkscape, ImageMagick, SoX, yt-dlp, and libvips.
- Recognize Final Cut Pro, Motion, Pixelmator Pro, Darkroom, and Luminar AI as manual-update media apps using actual bundle identity and receipt presence; keep them outside managed counts and automated actions.
- Show manual media apps in the picker, plain list, coverage report, and inventory metadata, with specific guidance and official links. Preserve unique row identities and managed-only filtering.
- Group registered npm sibling commands with their parent package only when executable paths match; retain unrelated same-name executables.
- Derive preferred managers for new generic entries from manifest kinds; map ImageMagick to its magick command.

## 2026.09.04-04

- Reviewed every catalog category; added media, automation, and dev-utils. Remotion leads media, with four new Homebrew-backed tools: DiffusionBee, Upscayl, FFmpeg, and Audacity (86 managed entries).
- Rank literal name/alias/description search and explain empty results; exclude status text from matching.
- Batch Homebrew check metadata and bound concurrent read-only provider checks; retain conservative failures and fresh mutation verification.
- Add coverage, enhanced doctor diagnostics, exclusions, dated holds, named groups, failed-item retry, and explicit project npm dependency inspection.
- Record per-tool durations, expose --timings, and keep live progress compact with completed/warning counts.
- Centralize typed package targets in the manifest and retain dedicated cross-manager migration aliases.

## 2026.09.04-03

- Added read-only `check` and `explain`, plus local `history` and per-tool `logs` commands.
- Added separate warning markers, actionable setup-script warnings, atomic run records, and bounded completed-run retention with active-run protection.
- Skip healthy current npm reinstalls using fresh metadata and generic Homebrew no-op upgrades using a conservative post-refresh snapshot; `--force` retains explicit repairs.
- Share Homebrew membership/version listings, reconcile managed shell paths once per process, and notice scoped npm package changes in inventory caches.
- Fetch the public runtime/catalog pair concurrently while retaining validation, activation, and rollback rules.
- Avoid rewriting unchanged media, synchronize the site version, and derive catalog contract counts from the manifest.

## 2026.09.04-02

- Unified update outcomes and before/after versions into one styled, responsive report, with quiet progress and local logs.

## 2026.09.04-01

- Added the official Remotion CLI and changed catalog search to contiguous, case-insensitive matching.

## 2026.08.27-02

- Audited the integrated `aiup list` performance program with independent cache, session, provider, Updates, mutation-safety, command, PTY, launcher, and publication regression evidence; the public implementation is closed, while the required private closure record remains blocked by its preserved canonical checkout.
- Hardened remote availability cache parsing so nonnumeric timestamps, extra TSV fields, malformed or control-bearing versions, and oversized provider responses fail safe and are repaired through a bounded live provider check.
- Added final regressions for strict cache metadata, the 1 MiB provider-response boundary, stale-lock recovery, cancellation during provider work, TTL and retention behavior, concurrent session isolation, all supported cleanup signals, and the rule that cache contents alone cannot invoke an updater.
- Coalesced two-worker enrichment into one atomic session publication and fzf reload, and made the PTY layout harness establish child geometry before exec so interaction and live-resize checks are deterministic.

## 2026.08.27-01

- Added an immediate virtual Updates category above the catalog. It distinguishes checking, verified newer, verified current, and unavailable-to-verify results without waiting for provider enrichment.
- Added stable `__update:<id>` aliases and an `__updates:all` action that map back to canonical catalog identities for preview, documentation, selection, and updates. Synthetic identities are rejected at provider and mutation boundaries.
- Added individual, selected, and explicit update-all execution through the existing authoritative update path. Batch candidates are confirmed by name, dependency ordered, revalidated immediately before each sequential mutation, deduplicated, and reported as successful, failed, skipped, or no longer applicable.
- Extended private TUI sessions with an atomically published, runtime/manifest/session/snapshot/version-bound update index. Cached availability accelerates display only; changed installed versions invalidate the pairing and can never authorize an update.
- Added deterministic update-category, alias, bulk-action, failure, refresh, corruption, cleanup, provider-coalescing, Homebrew-laziness, and continuity coverage.

## 2026.08.26-03

- Materialized complete local preview lines and installed versions in each validated TUI session. Cursor focus now uses one small indexed helper process; provider metadata starts only after the local preview is visible.
- Added current-version-keyed positive, current, and short failure caches; a 200 ms cancellable focus debounce; atomic writes; bounded retention; stale-lock recovery; and concurrent lookup coalescing compatible with Bash 3.
- Added installed-only background enrichment with two workers and one consolidated read-only Homebrew outdated snapshot. Workers are delayed until the picker is interactive and are cancelled and reaped on exit.
- Removed query persistence and full runtime row rebuilding from the per-character path. Collapsed-category search now transforms materialized session rows, while category, navigation, resize, and documentation-return actions stay session-local and use fzf field identity tracking.
- Added exact selection persistence and an incremental post-action snapshot refresh for dedicated app updates. Package-manager, installer, removal, cleanup, adoption, dependency, and PATH-affecting actions deliberately retain the wider authoritative rescan.
- Added deterministic provider/cache/cancellation/coalescing/version-change tests and measured session interaction regressions.

## 2026.08.26-02

- Added schema-versioned, fingerprinted, atomically published disposable catalog snapshots beneath the aiup state directory; invalid, stale, corrupt, partial, incompatible, symlinked, concurrent, and interrupted states fail safe and rebuild.
- Added bounded PID-plus-nonce TUI sessions that bind helpers to the exact validated runtime, manifest, view, and snapshot. fzf helpers execute that runtime directly and no longer refresh public generations or repeat full initialization during cursor movement, search, resize, or category navigation.
- Replaced per-field manifest `awk` scans with one-pass in-memory manifest data and one bounded static-preview renderer; made the system npm prefix lazy and pre-rendered session rows/previews.
- Opening interactive list/install/remove now uses an installed fzf without updating it. Missing fzf retains the established bootstrap/error path, while normal updates and `aiup only fzf` still maintain it.
- Every mutation path invalidates accelerators and revalidates the runtime, manifest, live filesystem, package metadata, and provider state immediately before work. `AIUP_PROFILE=1` reports concise stage timings on stderr.
- Added deterministic cache/session corruption, concurrency, interruption, pair-binding, cleanup, fzf-boundary, structural, and generous performance regression coverage.

## 2026-08-26: public presence and documentation closure

- Restored the owner-selected minimal, GitHub-first site: the aiup lockup, one authentic TUI animation, and one prominent repository destination. The README remains the explanatory product surface.
- Rebuilt the primary media from the real responsive TUI at 100 × 30 with six authentic states, exact Catppuccin/indexed colors, a 10.78-second continuous loop, and a static reduced-motion poster. The site contains no playback control or JavaScript.
- Published the complete favicon, Apple/PWA/maskable, Open Graph, and GitHub social-preview asset suite together with accurate metadata, JSON-LD, robots, sitemap, manifest, `llms.txt`, static 404, and security headers.
- Reconciled the public repository description, homepage, topics, issue/community surfaces, installation language, generated catalog, media provenance, and current macOS-only/pre-1.0 limitations. Wiki, Projects, and Discussions remain disabled; no tag, release, or CI workflow was manufactured.
- Recorded owner acceptance of the current minimal site and six-state media. True mobile/Safari, physical-device, screen-reader/assistive-technology, actual OS reduced-motion, and deployed social-preview acceptance remain optional separate evidence lanes. The greater-than-five-second autoplay without a control remains a documented WCAG 2.2.2 limitation.
- This public-presence and media work did not change the runtime version; `2026.08.25-02` remains the current macOS tool version.

## 2026.08.25-02

- The public launcher now activates each validated runtime/manifest pair as one immutable generation behind an atomic pointer and retains the previous complete generation as recovery evidence.
- The public installer downloads beside the destination, validates the launcher, and atomically replaces it; network-free regressions cover first install, safe replacement, invalid/partial input, spaced paths, idempotent PATH persistence, exact uninstall scope, activation failures, and later recovery.
- A dated primary-source audit records dispositions for all 83 starting entries: 73 confirmed, 7 corrected, 1 downgraded, and 2 removed, leaving 81 managed entries.
- Gemini CLI and Continue CLI are active; `n8n` now uses its official npm package; Pi, GSD, OpenCode, and Goose use current canonical sources; GPT4All is maintenance-only; `omp` and Plandex are detected-only when present.
- Homebrew adoption and recommended-category copy now state the controlled behavior precisely: aiup does not pass `--zap` or directly delete `~/Library`, while Homebrew and vendor behavior may vary.

## 2026.08.25-01

- Public installs no longer default to or probe a maintainer-specific checkout. `AIUP_SOURCE_PATH` is consulted only when a user deliberately sets a non-empty local-development path.
- The launcher now fetches, validates, version-matches, and activates the public runtime together with its catalog manifest. Failed, empty, invalid, mismatched, partial, and offline refreshes stop without executing the download or a stale cache.
- Installation, PATH persistence, prerequisites, network behavior, local development, and uninstall instructions now describe the public macOS contract without assuming Bash, Python 3, curl, Homebrew, or fzf is already usable.
- Network-free launcher regressions cover clean HOME/state fixtures, paths with spaces, first run, refresh, offline failure, explicit source override, and uninstall scope.

## 2026.08.23-01

- Official app updaters can declare a metadata endpoint template; Screenpipe now checks its official Tauri update manifest before downloading a DMG and refuses unverified fallback downloads.
- `pi-acp` now reports its npm package version even when its CLI emits no `--version` output, and removing Pi explicitly explains that the independently installed ACP adapter remains.
- Default update results distinguish current tools and skipped unmanaged apps from completed updates.

## 2026.08.21-02

- The interactive catalog now supports left/right category collapse/expand and Page Up/Page Down jumps between category rows.

## 2026.08.21-01

- `aiup list` now caches catalog/Homebrew ownership lookups during inventory scanning, so the fzf picker opens promptly even when many Homebrew packages are installed.

## 2026.08.20-25

- Homebrew taps already installed on a Mac are treated as prior user approval and trusted automatically; missing taps required by a selected tool still prompt before they are added and trusted.

## 2026.08.20-24

- Screenpipe now updates from the official architecture-specific stable DMG, verifies the bundle identity, code signature, and Gatekeeper assessment, preserves a rollback copy, and relaunches only when it was running.
- Installed untrusted Homebrew taps are displayed with their remote and automatically trusted as prior user-approved taps; newly required taps still require approval before they are added.
- Catalog validation now fails closed when an entry lacks its installer metadata, updater, remover, label, category, or documentation URL.

## 2026.08.20-23

- Update/install runs are now unattended: Homebrew receives `--yes`, child processes receive no terminal input, and duplicate Homebrew refreshes are skipped.
- Version summaries close stdin so terminal-oriented tools such as `pi-acp` cannot block aiup; unsupported downloaded apps are skipped during the default scan.

## 2026.08.20-22

- Historical: installed `aiup` temporarily preferred a maintainer checkout path for local testing. Version 2026.08.25-01 removed that machine-specific public default; local-checkout execution now requires an explicit `AIUP_SOURCE_PATH`.

## 2026.08.20-21

- Installed `aiup` now uses a live-sync launcher that fetches and validates the current public `main` runtime on every invocation, failing closed when it cannot refresh.

## 2026.08.20-20

- fzf is required infrastructure, managed as a Homebrew formula and refreshed during update runs.

## 2026.08.20-19

- Tab title is `aiup`. Favicon at `/favicon.ico`.

## 2026.08.20-18

- Open Graph and Twitter large image, JSON-LD, sitemap, robots.txt.

## 2026.08.20-17

- Site uses the official lockup and brand colors.

## 2026.08.20-16

- Public site is the product page. Install and how-to live in the repo.

## 2026.08.20-11

- Historical copy said settings always stay. The current contract is narrower: aiup does not pass `--zap` or directly delete `~/Library` during adoption.
- Command-line tools already on PATH get a Homebrew copy alongside.

## 2026.08.20-10

- Initial public source revision. No version tag or packaged installer was created.
