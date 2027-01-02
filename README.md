<p align="center">
  <img src="site/brand/derived/lockup.svg" alt="aiup terminal mark and wordmark" width="560" height="210" />
</p>

<p align="center">
  <strong>Manage AI and developer tools on one computer or across your fleet.</strong><br/>
  aiup is a single native Rust binary for macOS, Linux, and Windows.<br/>
  The interactive catalog is built in, and your inventory stays on your computer.
</p>

<p align="center">
  <a href="LICENSE">MIT license</a>
</p>

<p align="center">
  <a href="https://aiup.neuman.dev">🌐 aiup.neuman.dev</a>
  ·
  <a href="https://github.com/travisjneuman/aiup">⭐ GitHub</a>
  ·
  <a href="docs/install.md">⬇️ Install</a>
  ·
  <a href="docs/catalog.md">📚 Catalog</a>
  ·
  <a href="docs/privacy.md">🔒 Privacy</a>
  ·
  <a href="docs/status.md">🗺️ Status</a>
  ·
  <a href="CONTRIBUTING.md">🤝 Contribute</a>
  ·
  <a href="SECURITY.md">🛡️ Security</a>
</p>

---

<p align="center">
  <picture>
    <source media="(prefers-reduced-motion: reduce)" srcset="site/media/aiup-list-poster.png?v=20261014-04" />
    <img src="site/media/aiup-list.gif?v=20261014-04" alt="October 2026 aiup catalog in macOS Terminal showing the overview, Gemini search, Homebrew list, and a cancelled prompt" width="1020" height="618" />
  </picture>
</p>

<p align="center"><em>Catalog recorded on macOS in October 2026, before the Rust cutover.</em></p>

**Contents:** [One minute](#-one-minute) · [Ground rules](#-ground-rules) · [Keys](#-keys) · [Ownership and channels](#-ownership-and-channels) · [Catalog](#-whats-in-the-catalog) · [What aiup needs](#-what-aiup-needs) · [Status](#-status) · [Everyday commands](#everyday-commands) · [App cleanup](#app-cleanup-macos) · [Documentation map](#documentation-map) · [License](#-license)

## ⚡ One minute

Run the installer for your OS. It downloads the matching binary archive from GitHub Releases and checks its SHA-256 checksum.

macOS

```sh
curl -fsSL https://raw.githubusercontent.com/travisjneuman/aiup/main/macos/install-aiup | sh
export PATH="$HOME/.local/bin:$PATH"
```

Linux

```sh
curl -fsSL https://raw.githubusercontent.com/travisjneuman/aiup/main/linux/install-aiup | sh
export PATH="$HOME/.local/bin:$PATH"
```

Windows PowerShell

```powershell
irm https://raw.githubusercontent.com/travisjneuman/aiup/main/windows/install-aiup.ps1 | iex
```

Open a new terminal on Windows to pick up the PATH change. Run `aiup list` to open the catalog or `aiup check` to see pending updates. For a manual install, extract `aiup` or `aiup.exe` from the archive for your OS and CPU into a directory on your PATH. [GitHub Releases](https://github.com/travisjneuman/aiup/releases)

| You type | What happens |
|---|---|
| `aiup` | Update the system and supported installed software on this computer |
| `aiup list` | 🎛️ Full-screen interactive catalog |
| `aiup check` | List pending system and tool updates. Pass tool names to check just those tools |
| `aiup notify` | Check, then show a desktop notification when updates are ready ([schedule it yourself](docs/notify.md)) |
| `aiup fleet` | Run updates across your fleet and follow each computer in a live dashboard |
| `aiup explain remotion` | Show detection, manager, location, and next action |
| `aiup history --latest [TOOL]` | Show the newest saved run, or the newest run that included a tool |
| `aiup logs remotion` | Read just that tool's output from its latest saved run, in a pager |
| `aiup only grok` | 📦 Install or update one tool |
| `aiup remove grok` | 🗑️ Remove one managed tool through its owning package manager |
| `aiup doctor` | 🩺 Check for conflicts and setup warnings |
| `aiup self-update` | Verify and install the latest signed aiup release |

On macOS, a plain `aiup` includes Apple software updates, Homebrew packages outside the catalog, and App Store updates when `mas` is installed and you are signed in. Major macOS upgrades stay listed for you to install in System Settings. On Apple silicon, other macOS updates can ask for your Mac password, so `aiup fleet` and other runs without a terminal leave them for you and install the rest. On Linux and Windows, aiup runs the available system managers' full upgrades first, then handles installed catalog tools and package lanes. The Linux firmware lane is on by default. Windows Update installation requires an already elevated session.

Use `aiup check` or `aiup plan` to see pending updates before installing. System updates default to `auto`. Set `aiup settings system report` to list them or `aiup settings system ask` for a terminal prompt. Run `aiup system [--yes]` for just the system update lane. Named runs stay scoped. aiup reports when it finds a reboot is needed and leaves the restart to you. [Approved recipes](docs/recipes.md) can cover tools outside the catalog. Detected-only software and manual-update apps still need their own updater.

Installed-version checks run concurrently (half the system's CPU cores, clamped to 2 to 6 workers; `AIUP_CHECK_WORKERS` overrides). Before Homebrew upgrades run, aiup prefetches the outdated formulae and casks it is about to upgrade (`AIUP_BREW_PREFETCH=0` turns this off). User-space package lanes can run concurrently where safe (`AIUP_PARALLEL=0` runs everything one at a time). Use `--timings` to see elapsed time.

After a plain update run, when `cleanup` is set to `auto` (the default), aiup prunes the package caches it uses: Homebrew (`brew cleanup --prune=all`), npm (`npm cache clean --force`), uv (`uv cache prune`), and once a day pnpm's shared package store (`pnpm store prune`). It skips any manager that already has a process running. Set `AIUP_CLEANUP_CACHES=0` or `aiup settings cleanup review` to leave caches alone.

Supply-chain checks during a run:

- **npm provenance.** If the installed version of an npm tool was published with a provenance record and the new version has none, aiup asks before installing in a terminal. Without a terminal it leaves the tool alone and defers it. `AIUP_NPM_PROVENANCE_CHECK=0` turns this off.
- **npm install scripts.** aiup passes `--ignore-scripts` by default. For tools that need scripts, it names the packages allowed to run them. npm 11.19 and later 11.x releases use a strict preflight that can stop the install. [npm 12](https://github.com/npm/cli/releases/tag/v12.0.0) blocks unlisted scripts at execution. Older npm versions defer these tools. Approval applies to package names across versions.
- **Homebrew attestations.** When the GitHub CLI (`gh`) is installed and signed in, aiup enables Homebrew bottle attestation verification (`HOMEBREW_VERIFY_ATTESTATIONS=1`). Without `gh` or a sign-in it stays off, so Homebrew never installs `gh` on its own. `AIUP_BREW_ATTESTATIONS=0` turns it off.

Each update run ends with a table showing `Tool`, `Channel`, `Result`, `Before`, `After`, and `Note`. Quiet unchanged rows covered by the system pass are hidden by default; warnings, changes, skips, and failures stay visible. A tool whose version went down shows as `downgraded`. Use `aiup --show-unchanged` for the full table; saved history always retains every result. The table respects `NO_COLOR`, `--plain`, and redirected output.

Routine installer output is saved in a private run log under `~/.local/share/aiup/logs/` on macOS, `${XDG_STATE_HOME:-~/.local/state}/aiup/logs/` on Linux, and `%LOCALAPPDATA%\aiup\state\logs\` on Windows; `aiup --verbose` also streams it. A **!** marks tools with provider warnings even when their version is unchanged. Dry runs are labeled **planned**, never updated.

Each category heading in `aiup list` shows its name, a ten-cell fill bar, and an `installed/total` count. Detected commands include owner and version evidence where recognizable. See [command insights](docs/command-insights.md).

Maintenance controls:

```bash
aiup check --timings                # see read-only check elapsed time
aiup coverage                       # compact support and detection gaps
aiup coverage --all                 # expand all installed and detected rows
aiup coverage --new                 # items added or removed since the last plain run
aiup doctor                         # PATH conflicts, duplicates, setup warnings
aiup doctor --details               # expanded detection detail
aiup exclude remotion               # persistently skip its updates
aiup include remotion               # restore updates
aiup hold remotion 2026-12-31       # skip through this date, inclusive
aiup unhold remotion
aiup group set video remotion ffmpeg macwhisper
aiup group check video
aiup group run video                # update installed members; honor preferences
aiup retry                          # retry failed tools from saved runs
aiup project /path/to/project       # read declared npm dependency ranges only
aiup export my-setup.json           # save installed tools, packages, and preferences
aiup import my-setup.json           # on another computer: show what it adds, ask, install
aiup check --json                   # results as JSON for your own scripts
```

`--json` prints JSON on stdout for update runs, `check`, `plan`, `group run`, `group check`, `system`, `inventory`, `catalog`, and `fleet`. Exit status is 0 when everything worked, 1 when something failed, 2 for a mistyped command, and 130 after Ctrl-C. A mistyped command prints one line pointing to `aiup help`. See [scripting and moving to another computer](docs/scripting.md).

Preferences are stored locally in `preferences.json` (`~/.local/share/aiup/preferences.json` on macOS, `${XDG_CONFIG_HOME:-~/.config}/aiup/preferences.json` on Linux, `%LOCALAPPDATA%\aiup\config\preferences.json` on Windows). Exclusions and holds apply to individual update jobs, including with `--force`. On Linux and Windows, full system upgrades follow the package manager's own rules for holds and exclusions. aiup holds expire after the indicated local calendar date. Named groups leave absent members alone by default. `--dry-run` prevents preference writes. Use `--no-install retry` to keep `retry` from installing a missing tool.

The built-in catalog uses Ratatui for the terminal interface and `nucleo-matcher` for fuzzy search. The Rust binary embeds the catalog and its platform install targets at build time.

Media work is split four ways. **Creative apps** (`media`) holds Remotion and editors and recorders such as Blender, OBS, GIMP, and Krita. **Voice and dictation** (`voice`) holds dictation apps, meeting note takers, transcription, and text-to-speech. **Image and video AI** (`image-gen`) holds image and video generation apps and CLIs. **Media tools** (`media-tools`) holds ffmpeg, ImageMagick, yt-dlp, and other converters. Creative apps also recognizes installed manual-update apps; those remain inspect-only, stay out of managed counts, and never enter automated updates. `--view managed` hides manual rows; `--view detected` shows detected-only inventory. Catalog availability does not install apps, download models, or confer vendor licenses. See the [category and maintenance review](docs/media-and-maintenance-2026-09-04.md) and [media expansion review](docs/media-expansion-2026-09-04.md).

aiup retains the latest **20 completed runs** by default (`AIUP_LOG_LIMIT=1..100` overrides this). Active runs and recent legacy logs are protected; interrupted runs remain inspectable. `aiup history [tool]` reads results, and `aiup logs [tool]` reads the latest log or its tool section (in `$PAGER` or `less` when stdout is a terminal; `AIUP_NO_PAGER=1` prints straight through). Log cleanup only touches recognized aiup run files and never follows symlinks. Logs stay on your computer.

`aiup check [tools...]` checks versions without updating software or changing shell profiles. Each tool is compared with the source it installs from (Homebrew API or CLI, npm, PyPI, distro managers, or vendor release endpoints). Add `--refresh` for fresh provider reads. Unsupported or failed checks are reported as **unverified**, not current. When an update is available, `aiup check` and `aiup plan` look up a GitHub release link without a login and cache it in `release-notes.json` (`AIUP_RELEASE_NOTES=0` skips release links). `aiup explain <tool>` shows the installation manager, version, path, and status. Checks may update local metadata caches, but never install tools.

### 🔄 How aiup updates itself

Normal runs do not fetch self-updates automatically. Run `aiup self-update --check` to look for a newer signed release. `aiup self-update` fetches `release-v2.json`, `SHA256SUMS`, and `SHA256SUMS.sig` from GitHub Releases, verifies the Ed25519 signature and SHA-256 checksums, and atomically replaces the installed binary. You can open the installed catalog offline. Package managers and release checks use the network as needed.

### Several computers

`aiup fleet` runs on this computer and on the remote hosts in your fleet list over SSH. Its live dashboard shows progress, phase, and a per-host log drawer. Use `--only` or `--exclude` to filter hosts, `--plain` for line-by-line output, or `--json` for structured output (including drift summaries). `aiup fleet status` shows the latest saved state, and `aiup fleet tail HOST` shows the end of that computer's saved log.

If SSH drops, fleet tries to reattach to the remote run and resume its event stream. On v1 hosts it looks for a recent history entry instead. If `aiup fleet status` shows separate latest history, check the log ID before relying on it. Another update may have run since. Tailscale updates run last so connections stay up for the rest of the work. See the [fleet guide](docs/fleet.md).

### Install channels

Each tool defaults to the official channel that gets new releases first (or the preferred platform manager). Where a tool has more than one official package, the others are alternates. `aiup channel` lists those tools, `aiup channel TOOL` shows each channel's package and latest version, and `aiup channel TOOL CHANNEL` (or `default`) picks one. The next `aiup only TOOL` installs from that channel.

One setting covers every tool without an explicit pick: `aiup channel --policy newest|keep|system|CHANNEL`. `newest` is the default. `keep` updates each tool from wherever it is installed now. `system` prefers the platform system manager, and a specific manager name (such as `brew`, `winget`, `apt`, or `npm`) prefers that channel where available. A per-tool pick made with `aiup channel TOOL CHANNEL` always wins over the policy, and `aiup channel TOOL default` hands the tool back to it. `aiup channel --policy` on its own shows the current setting.

For npm tools, aiup links verified commands into `~/.local/bin` by default on macOS and Linux. On Windows it appends its npm directory to your user PATH. Open a new terminal. If an older copy still runs, see [npm command setup and recovery](docs/install.md#npm-command-setup-and-recovery).

When another channel has a newer release than the one a tool uses, `aiup check` and `aiup plan` include a hint naming the channel and version. Nothing switches until you run `aiup channel`.

On macOS, Screenpipe uses a manifest-checked official DMG updater that checks the installed bundle version before downloading, validates the replacement before activation, restores the prior app bundle if activation fails, and deletes the temporary code backup after activation succeeds. Recordings, settings, and user data are not touched.

## ✨ Ground rules

<table>
<tr>
<td width="50%">

### 🔍 Removed tools stay removed
A plain `aiup` leaves removed optional catalog tools out. System package upgrades can add new dependencies.

</td>
<td width="50%">

### Administrator access

In an interactive macOS or Linux update run, aiup asks for `sudo` up front when needed and keeps the session active while it works (`aiup settings sudo upfront|prompt|never`). Pass `--no-sudo` to skip privileged work. Remote runs use `sudo -n`. `aiup doctor --sudo-setup` prints a sudoers snippet for unattended system updates. `aiup doctor --fix` prints steps to resolve commands that shadow each other on PATH. On Windows, start an elevated terminal for updates that need Administrator access.

</td>
</tr>
<tr>
<td>

### 🍺 Homebrew and package extras
On macOS, `aiup list` shows installed Homebrew casks (`homebrew/casks`) and formulae (`homebrew/formulae`) outside the main catalog. On Linux and Windows, `packages/<manager>` shows installed extras per manager.

</td>
<td>

### 🔒 Inventory stays local
aiup never uploads PATH, app bundles, or package inventory. Package updates and release checks still use the network. aiup also tries to turn off telemetry for supported installs of Vercel CLI, Kiro CLI, Homebrew, Cua Driver, cmux, Go, RTK, and Atuin update checks. [Privacy →](docs/privacy.md)

</td>
</tr>
</table>

### 🔎 Software aiup finds but doesn't manage

The managed catalog is curated around reviewed install, update, and remove contracts. Local inventory also discovers unmanaged app bundles, global packages, and user-facing PATH binaries. Those rows are clearly marked detected-only and kept separate from managed catalog tools. aiup will not guess how to update them. Project-local dependencies, temporary `npx` downloads, and agent skills are not global installed tools. Remotion is managed as `@remotion/cli`; individual video projects still need their own matching Remotion dependencies.

<p align="center">
  <img src="site/media/aiup-list-collapsed.png" width="46%" alt="October 2026 macOS aiup overview in Terminal with collapsed categories and installed counts" />
  <img src="site/media/aiup-list-search.png" width="46%" alt="October 2026 macOS aiup search result for Gemini with its installed version" />
</p>

## 🎛️ Keys

| Key | Action |
|---|---|
| <kbd>enter</kbd> | Toggle a category or act on the focused or selected tools |
| <kbd>tab</kbd> | Select or deselect a tool |
| <kbd>ctrl</kbd>+<kbd>x</kbd> | Clear the selection |
| <kbd>alt</kbd>+<kbd>↑</kbd> / <kbd>↓</kbd> or <kbd>ctrl</kbd>+<kbd>y</kbd> / <kbd>e</kbd> | Scroll the preview |
| <kbd>↑</kbd> / <kbd>↓</kbd> or <kbd>ctrl</kbd>+<kbd>k</kbd> / <kbd>ctrl</kbd>+<kbd>j</kbd> | Move up or down |
| <kbd>←</kbd> / <kbd>→</kbd> | Collapse / expand this category |
| <kbd>pgup</kbd> / <kbd>pgdn</kbd> | Move ten rows at a time |
| <kbd>ctrl</kbd>+<kbd>w</kbd> | Delete the last word in the search query |
| <kbd>ctrl</kbd>+<kbd>u</kbd> | Clear search query |
| <kbd>ctrl</kbd>+<kbd>g</kbd> | Jump to a category |
| <kbd>ctrl</kbd>+<kbd>v</kbd> | Cycle through list views (`overview`, `all`, `installed`, `managed`, `detected`, `available`) |
| <kbd>ctrl</kbd>+<kbd>s</kbd> | Switch between ID and label sorting |
| <kbd>ctrl</kbd>+<kbd>r</kbd> | Update the focused or selected installed tools |
| <kbd>ctrl</kbd>+<kbd>d</kbd> | Remove the focused or selected managed tools |
| <kbd>ctrl</kbd>+<kbd>o</kbd> | Open the focused tool's documentation URL |
| <kbd>?</kbd> | Show the key guide |
| <kbd>esc</kbd> | Clear the search, clear the selection, then close the catalog |

Type to search across categories. The overview starts with collapsed categories and shows the Updates category as checks stream in. Use `aiup list --view installed` for installed software, `--view detected` for local detections, or `--category ID` to open one category.

## 🍺 Ownership and channels

Run `aiup owners` to find out which package manager owns each installed app or command, and `aiup duplicates` to spot shadowed binaries across PATH. Use `aiup channel TOOL` to see the install channels aiup supports for a catalog tool.

<p align="center">
  <img src="site/media/aiup-list-homebrew.png" alt="Historical October 2026 macOS Homebrew list view in Terminal" width="1020" height="618" />
</p>

*Historical October 2026 macOS picker screenshot, from before the Rust v2 cutover.*

## 📚 What's in the catalog

The catalog organizes tools into categories with macOS, Linux, and Windows targets. For the current entry list, counts, and platform channels, see **[docs/catalog.md](docs/catalog.md)** and [`site/catalog.json`](site/catalog.json).

| | Category | What |
|---|---|---|
| ⚙️ | **Essentials** (`infra`) | Runtimes and installers other tools need |
| 🤖 | **Coding assistants** (`coding-agents`) | Terminal coding agents from AI and developer tool companies |
| 🤝 | **Community coding agents** (`community-agents`) | Open-source and independent agents that write and edit code in the terminal |
| 🧰 | **Agent helpers** (`agent-tools`) | Add-ons for coding agents: usage reports, specs, memory, status lines, rules |
| 🖥️ | **Agent workspaces** (`workspaces`) | Desktop apps that run and manage coding agents |
| 🎛️ | **Agent orchestrators** (`orchestrators`) | Run several coding agents side by side, often one git worktree each |
| ✏️ | **Code editors** (`editors`) | Places you type code |
| ⌨️ | **Terminals** (`terminals`) | Places you run commands |
| 🧩 | **MCP tools** (`mcp`) | Tools to run, test, and connect MCP servers |
| 🛡️ | **Sandboxes** (`sandboxes`) | Containers, VMs, and sandboxes for running agents apart from your files |
| 🔌 | **ACP adapters** (`adapters`) | Connect agents to editors and scripts over the Agent Client Protocol |
| 💬 | **Chat assistants** (`chat`) | Cloud chat apps |
| 🌐 | **AI browsers** (`browsers`) | AI browsers, and command-line tools that let agents drive a browser |
| ⚡ | **Automation** (`automation`) | General-purpose agents and workflow automation |
| 🧠 | **Local model runtimes** (`local-ai`) | Model runtimes and servers that run on your computer |
| 💻 | **Local model apps** (`local-apps`) | Desktop apps for running models on your computer |
| 🎙️ | **Voice and dictation** (`voice`) | Dictation, transcription, meeting notes, and speech |
| 🎨 | **Image and video AI** (`image-gen`) | AI apps and tools that generate or edit images and video |
| 🎬 | **Creative apps** (`media`) | Editors and recorders for video, images, audio, and 3D, where AI is not the main feature |
| 🎞️ | **Media tools** (`media-tools`) | Command-line tools for converting and downloading media |
| 🔧 | **AI utilities** (`llm-utils`) | Command-line LLM tools, and converters that turn files into text for models |
| 🛠️ | **Developer tools** (`dev-utils`) | Development, search, data, and deployment utilities |

Full list → **[docs/catalog.md](docs/catalog.md)** · Homebrew → **[docs/homebrew.md](docs/homebrew.md)**

Contributors refresh `docs/catalog.md`, `site/catalog.json`, and the `Catalog tools` metric in `showcase.json` with `aiup catalog --sync-docs`. See [public catalog facts](docs/public-catalog-facts.md).

Research notes → **[2026-10-14 catalog review](docs/catalog-review-2026-10-14.md)** · **[catalog research](docs/catalog-research.md)** · **[dated 83-entry accuracy audit](docs/catalog-accuracy-2026-08-25.md)** · TUI review → **[layout and navigation](docs/tui-research.md)**

## 🧰 What aiup needs

| Need | Why |
|---|---|
| macOS 14+ | Apple silicon and Intel release builds |
| Linux with glibc 2.31+ | ARM64 and x86-64 release builds |
| Windows x64 | Native Windows release build |
| Platform package managers | aiup calls the manager for the updates you run, such as Homebrew, apt, pacman, dnf, zypper, winget, Scoop, npm, or uv |
| SSH | Fleet needs SSH access to each remote computer |

The native binary and its catalog require no Bash, Python, or `fzf`. Individual tools can have their own dependencies.

## 🗺️ Status

aiup ships as a single native Rust binary across macOS, Linux, and Windows. The site media shows the October 2026 macOS catalog from before the Rust cutover. See **[current status](docs/status.md)** and the [release history](CHANGELOG.md).

| Area | Status |
|---|---|
| 🍎 macOS | macOS 14+, Apple silicon and Intel |
| 🌐 Site | [aiup.neuman.dev](https://aiup.neuman.dev) |
| 🐧 Linux | ARM64 and x86-64 (glibc 2.31+) |
| 🪟 Windows | x64 |

## Everyday commands

| Command | What it does |
|---|---|
| `aiup welcome` | Concise getting-started summary of core commands |
| `aiup attention` | Doctor warnings, unfinished tools from saved runs, exclusions, and holds |
| `aiup plan` / `aiup plan --all` | Compact or full preview of planned updates and release-note links; no package changes |
| `aiup owners` | Local installation ownership, paths, and package managers |
| `aiup duplicates` | Active PATH selection and shadowed copies; never automatically removes duplicates |
| `aiup channel [TOOL [CHANNEL\|default]]` | Lists tools with multiple channels, shows a tool's channels and latest versions, or picks one |
| `aiup channel --policy [newest\|keep\|system\|CHANNEL]` | Shows or sets the default install channel policy |
| `aiup resume` | Retries pending, deferred, cancelled, or failed tools from saved runs; never installs |
| `aiup retry` | Retries failed tools from saved runs |
| `aiup settings cleanup auto` / `review` | Enable or skip automatic post-update package cache cleanup |
| `aiup settings updater TOOL PATH` / `off` | Update a tool with your own script, or go back to aiup's updater ([details](docs/recipes.md#use-your-own-updater-for-a-catalog-tool)) |
| `aiup cleanup history` | Cleanup entries from retained run history |
| `aiup --plain list` | Plain table output without colors or the interactive picker |

Also in `aiup help`: `aiup install [TOOLS...]`, `aiup preview <tool>`, `aiup docs --print <tool>` (print the URL instead of opening it), `aiup preferences`, `aiup group remove NAME`, `aiup list --detected` (print the local inventory table), `aiup catalog --markdown`, `aiup catalog --contracts`, `aiup catalog --sync-docs`, `aiup setup-path DIR...`, `aiup attach RUN_ID`, and `aiup version`. `uninstall` is an alias for `remove`, `home` and `open` are aliases for `docs`, and `full` and `core` are aliases for `update`.

Ctrl-C stops the running command, skips tools not reached yet, and saves the partial results so `aiup resume` can pick them up. aiup never replaces an open macOS app: it defers that update until you quit the app, then `aiup resume` finishes it. Apps that update themselves report `self-updated` when the installed app bundle is already at or past Homebrew's version, and aiup skips the Homebrew download.

## App cleanup (macOS)

Cleanup on macOS stays preview-first and narrowly scoped:

- `aiup cleanup homebrew` is **bulk preview only**. It lists observed Homebrew casks whose app bundle is missing from disk. Bulk `--apply` is not supported.
- To finish removing one confirmed missing Homebrew cask, run a single target with `--apply`, for example `aiup cleanup bc:alt-tab --apply`. aiup checks again before invoking Homebrew uninstall without `--zap`.
- aiup never passes Homebrew `--zap` and never deletes files under `~/Library`.
- `aiup cleanup history` lists recorded cleanups from retained run history (it does not take `--apply`).
- `aiup list` and `aiup check` never remove anything.

## Documentation map

| Need / keywords | Open |
|---|---|
| Every doc, dated reviews | [docs/README.md](docs/README.md) |
| Install, PATH, offline, uninstall | [docs/install.md](docs/install.md) |
| Linux or Windows install, privileges, state | [linux/README.md](linux/README.md) · [windows/README.md](windows/README.md) |
| Historical Python runtime design | [docs/cross-platform-design.md](docs/cross-platform-design.md) |
| Catalog entries and counts | [docs/catalog.md](docs/catalog.md) · [public catalog facts](docs/public-catalog-facts.md) |
| Homebrew, cleanup, install channels | [docs/homebrew.md](docs/homebrew.md) |
| Privacy and network boundaries | [docs/privacy.md](docs/privacy.md) |
| Scope, status, limitations | [docs/status.md](docs/status.md) |
| JSON, exit status, export, and import | [docs/scripting.md](docs/scripting.md) |
| Fleet updates across SSH hosts | [docs/fleet.md](docs/fleet.md) |
| Your own recipes for tools outside the catalog | [docs/recipes.md](docs/recipes.md) |
| Update notifications and scheduling | [docs/notify.md](docs/notify.md) |
| Architecture and design system | [ARCHITECTURE.md](ARCHITECTURE.md) · [DESIGN.md](DESIGN.md) |
| Contribute, report a bug, security | [CONTRIBUTING.md](CONTRIBUTING.md) · [SUPPORT.md](SUPPORT.md) · [SECURITY.md](SECURITY.md) |
| Release history | [CHANGELOG.md](CHANGELOG.md) |

```mermaid
graph LR
  RD[README] --> DX[docs/README]
  RD --> IN[install]
  RD --> CT[catalog]
  RD --> PV[privacy]
  RD --> ST[status]
  RD --> AR[ARCHITECTURE / DESIGN]
  DX --> SC[scripting]
  DX --> FL[fleet]
  DX --> HB[homebrew]
  DX --> NT[notify]
  DX --> DR[dated reviews]
  RD --> CO[CONTRIBUTING]
```

## 📜 License

[MIT](LICENSE) · [Contributing](CONTRIBUTING.md) · [Security](SECURITY.md) · [Support](SUPPORT.md) · [travisjneuman/aiup](https://github.com/travisjneuman/aiup)
