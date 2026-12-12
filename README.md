<p align="center">
  <img src="site/brand/derived/lockup.svg" alt="aiup terminal mark and wordmark" width="560" height="210" />
</p>

<p align="center">
  <strong>Manage AI and developer tools on one computer or across your fleet.</strong><br/>
  aiup v2 is a single native Rust binary for macOS, Linux, and Windows. A stripped build is about 3.4 MB.<br/>
  The interactive catalog is built in, and your inventory stays on your computer.
</p>

<p align="center">
  <img alt="macOS, Linux, and Windows" src="https://img.shields.io/badge/macOS%20%7C%20Linux%20%7C%20Windows-4EF0C4?style=for-the-badge&labelColor=0B0C23" />
  <img alt="inventory stays local" src="https://img.shields.io/badge/inventory-stays%20local-5CE1FF?style=for-the-badge&labelColor=111" />
  <img alt="MIT" src="https://img.shields.io/badge/license-MIT-d67bff?style=for-the-badge&labelColor=111" />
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
    <img src="site/media/aiup-list.gif?v=20261014-04" alt="October 2026 aiup catalog in macOS Terminal with a Gemini search, Homebrew recommendations, and a Raycast adoption prompt" width="1020" height="618" />
  </picture>
</p>

<p align="center"><em>Catalog recorded on macOS in October 2026, before the Rust cutover.</em></p>

**Contents:** [One minute](#-one-minute) · [Ground rules](#-ground-rules) · [Keys](#-keys) · [Already installed](#-already-installed-just-not-via-homebrew) · [Catalog](#-whats-in-the-catalog) · [What aiup needs](#-what-aiup-needs) · [Status](#-status) · [Everyday commands](#everyday-commands) · [AppCleaner](#apps-removed-with-appcleaner) · [Documentation map](#documentation-map) · [License](#-license)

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
| `aiup list` | 🎛️ Full-screen catalog |
| `aiup check` | List pending system and tool updates. Pass tool names to check just those tools |
| `aiup notify` | Check, then show a macOS notification when updates are ready ([schedule it yourself](docs/notify.md)) |
| `aiup fleet` | Run updates across your fleet and follow each computer in a live dashboard |
| `aiup explain remotion` | Show detection, manager, location, and next action |
| `aiup history` | Recent update results; optionally filter by tool |
| `aiup logs remotion` | Read just that tool’s output from its latest saved run, in a pager |
| `aiup only grok` | 📦 Install or update one tool |
| `aiup remove grok` | 🗑️ Remove one managed tool; its settings and sessions are named first and moved to Trash |
| `aiup doctor` | 🩺 Check for conflicts and setup warnings |
| `aiup self-update` | Download and install the latest signed aiup release |

On macOS, a plain `aiup` includes Apple software updates, Homebrew packages outside the catalog, and App Store updates when `mas` is installed and you're signed in. Major macOS upgrades are listed for you to install in System Settings. On Linux and Windows, aiup runs the available system managers' full upgrades first, then handles installed catalog tools and package lanes. The Linux firmware lane is on by default. Windows Update installation requires an already elevated session.

Use `aiup check` or `aiup plan` to see pending updates before installing. System updates default to `auto`. Set `aiup settings system report` to list them or `aiup settings system ask` for a terminal prompt. On Linux and Windows, `aiup system [--yes]` runs just the system managers. Named runs stay scoped. aiup reports when it finds a reboot is needed and leaves the restart to you. [Approved recipes](docs/recipes.md) can cover tools outside the catalog. Detected-only software and manual-update apps still need their own updater.

Installed-version reads run concurrently (half the Mac's cores, 2 to 6 workers; `AIUP_CHECK_WORKERS` overrides). Homebrew availability uses one shared snapshot; confirmed-current packages avoid repeated inventory scans. Before the first Homebrew upgrade, aiup downloads every outdated formula and cask it is about to upgrade in one `brew fetch`, so Homebrew downloads them in parallel; the upgrades themselves still run one at a time, and open apps are left out of that download (`AIUP_BREW_PREFETCH=0` turns it off). Once Homebrew's upgrades start, plain npm tools and uv tools update in two background lanes beside them, one tool at a time in each, and their results join the report in the usual order. Tools with their own updater still run one at a time. Node and uv update first, so the lanes use the new versions, and a lane is not started while the run still has to upgrade what it runs on (Node for npm; uv or a Python for uv) or a Homebrew formula those need, such as icu4c or openssl. `AIUP_PARALLEL=0` runs everything one at a time. App shutdown and replacement can still dominate a run; `--timings` exposes those phases.

After each update run, aiup clears the download caches it filled: Homebrew's old versions and downloaded installers, npm's package cache and its debug logs, and uv's cache. It also deletes previous versions that installers keep beside the current one (older Claude Code and Cursor Agent versions, Antigravity's `agy.*.old` copies), and once a day prunes pnpm's shared package store of packages no project uses. It skips a cache while another brew, npm, uv or pnpm process is using it, and leaves a version that is still open in a running program for the next run. The last line says how much space came back. Set `AIUP_CLEANUP_CACHES=0` to keep them.

Supply-chain checks during a run:

- **npm provenance.** If the installed version of an npm tool was published with a provenance record (a signed note from the build service saying which source and build made it) and the new version has none, aiup explains that, names who published each version, links the release page and asks before installing. Without a terminal it leaves the tool alone and says so. `AIUP_NPM_PROVENANCE_CHECK=0` turns this off.
- **npm install scripts.** npm 11.19 and newer hold back install scripts by default. aiup lets through only the ones each tool needs (for example esbuild and workerd for Wrangler).
- **Homebrew attestations.** When the GitHub CLI (`gh`) is installed and signed in, aiup has Homebrew check each bottle's signed build attestation. Without `gh` or a sign-in it stays off, so Homebrew never installs `gh` on its own. `AIUP_BREW_ATTESTATIONS=0` turns it off.

Each update run ends with one color-coded table. Current rows (unchanged tools and apps that updated themselves) are hidden by default; warnings, changes, skips, and failures stay visible. A tool whose version went down, which Homebrew can do when it repoints a formula, shows as `downgraded`. Use `aiup --show-unchanged` for the full table; saved history always retains every result. The last line suggests `aiup resume` only when something is unfinished and `aiup attention` only when something needs a look.

The table shows: tool, outcome, and version. Actual changes show `before → after`; unchanged versions, skips, failures, and unavailable versions remain distinct. Skip reasons and provider warnings appear beneath the relevant row. The report uses the catalog palette, stacks neatly in narrow terminals, and respects `NO_COLOR` and redirected output.

Routine installer output is saved in a private run log under `~/.local/share/aiup/logs/`; `aiup --verbose` also streams it. A **!** marks tools with provider warnings even when their version is unchanged. Blocked setup scripts receive an explicit review message and a tool-log command. Dry runs are labeled **planned**, never updated.

A removed app with a leftover Homebrew receipt is skipped with an explanation; aiup does not silently reinstall it or erase the receipt. The Updates category includes informational rows for checks that could not finish, so an unsuccessful check is visible even when no updates were confirmed.

Each category heading shows its name, a ten-cell bar for how much of it is on your Mac, and a count such as `3 of 12 installed`. Detected commands include owner, description, metadata-based version evidence, and update guidance where recognizable. See [command insights](docs/command-insights.md).

New maintenance controls:

```bash
aiup check --timings               # see where read-only checking spends time
aiup coverage                      # compact support and detection gaps
aiup coverage --all                # expand all installed and detected rows
aiup doctor                        # PATH conflicts, duplicates, setup warnings
aiup doctor --details               # comprehensive legacy detection detail
aiup exclude remotion              # persistently skip its updates
aiup include remotion              # restore updates
aiup hold remotion 2026-09-30       # skip through this date, inclusive
aiup unhold remotion
aiup group set video remotion ffmpeg macwhisper
aiup group check video
aiup group run video               # update installed members; honor preferences
aiup retry                         # retry failed, deferred or cancelled tools; may install a missing one
aiup project /path/to/project       # read declared npm dependency ranges only
aiup export my-mac.json            # save tools, Homebrew packages and preferences
aiup import my-mac.json            # on another Mac: show what it adds, ask, install
aiup check --json                  # results as JSON for your own scripts
```

`--json` prints a run's or a check's results as JSON on stdout. Exit status is 0 when everything worked, 1 when something failed, 2 for a mistyped command and 130 after Ctrl-C. A mistyped command gets one line pointing to `aiup help`. See [scripting and moving to another Mac](docs/scripting.md).

Preferences are local in `~/.local/share/aiup/preferences.json` on macOS. Exclusions and holds apply to individual update jobs, including with `--force`. On Linux and Windows, full system upgrades follow the package manager's own rules for holds and exclusions. aiup holds expire after the indicated local calendar date. A held missing prerequisite stops dependent work. Named groups leave absent members alone by default. `--dry-run` prevents preference writes. `retry` may reinstall a failed absent tool. Use `--no-install retry` to prevent that.

The built-in catalog uses Ratatui for the terminal interface and `nucleo-matcher` for fuzzy search. The Rust binary embeds the catalog and its platform install targets at build time.

Media work is split four ways. **Creative apps** (`media`) holds Remotion and the editors and recorders: Blender, OBS, GIMP, Krita and the rest. **Voice and dictation** (`voice`) holds dictation apps, meeting note takers, Whisper and Parakeet transcription, and text-to-speech. **Image and video AI** (`image-gen`) holds Comfy Desktop, Draw Things, LTX Desktop and mflux. **Media tools** (`media-tools`) holds ffmpeg, ImageMagick, yt-dlp and the other converters. The Creative apps category also recognizes five installed apps with **manual update** guidance: Final Cut Pro, Motion, Pixelmator Pro, Darkroom, and Luminar AI. Those remain inspect-only, are excluded from managed counts, and never enter automated updates. `--view managed` hides manual rows; `--view detected` retains them in the inventory. Catalog availability does not install apps, download models, or confer vendor licenses. See the [category and maintenance review](docs/media-and-maintenance-2026-09-04.md) and [media expansion review](docs/media-expansion-2026-09-04.md).

aiup retains the latest **20 completed runs** by default (`AIUP_LOG_LIMIT=1…100` overrides this). Active runs and recent logs from older aiup versions are protected; interrupted runs remain inspectable. `aiup history [tool]` reads results, and `aiup logs [tool]` reads the latest log or its exact tool section (in `less` when the output is a terminal; `AIUP_NO_PAGER=1` prints it straight through). Log cleanup only touches recognized aiup run files and never follows symlinks. Logs stay on your Mac.

Npm packages are not reinstalled when fresh provider metadata exactly matches a healthy installation in aiup’s prefix. Homebrew no-op upgrades are skipped only after a valid post-refresh outdated snapshot. Missing, broken, newer, or unverifiable installations keep the existing update path; `--force` bypasses these shortcuts for repairs. Native updaters and manager-switch rules remain in effect.

`aiup check [tools…]` checks versions without updating software or changing shell profiles. Each tool is compared with the source it installs from: Homebrew's metadata (refreshed when older than 15 minutes) or the vendor's release channel, npm or PyPI, all fetched in one concurrent pass. Availability may use the same short-lived cache as the catalog; add `--refresh` for fresh provider reads. Unsupported or failed checks are **unverified**, not current. Each tool with an update gets a "What's new" line: the release title and first lines from the project's GitHub release, with a link. Release notes are fetched once per version without a GitHub login and cached; `AIUP_RELEASE_NOTES=0` skips them. `aiup explain <tool>` shows the installation manager and why an update is available, skipped, or unverified. Checks may update aiup’s local metadata cache, but never install tools. See the [maintenance and performance review](docs/maintenance-and-performance-2026-09-04.md) for scope and evidence.

### 🔄 How aiup updates itself

Run `aiup self-update --check` to look for a newer release. `aiup self-update` verifies the Ed25519 signature on `SHA256SUMS`, checks the download against it, and replaces the installed binary. You can open the installed catalog offline. Package managers and release checks use the network as needed.

### Several computers

`aiup fleet` runs on the computers in your fleet list and connects to remote hosts over SSH. Its live dashboard shows progress and logs per computer. Use `--only` or `--exclude` to choose where a run goes. `aiup fleet status` shows the latest state. `aiup fleet tail HOST` shows the end of that computer's saved log.

Fleet v2 streams line-delimited JSON (NDJSON) events. Remote runs are detached so they can continue if SSH drops. Fleet reconnects and resumes the stream where it left off. It runs Tailscale updates last so the connections stay up for the rest of the work. See the [fleet guide](docs/fleet.md).

Normal package updates are unattended: Homebrew package confirmations are accepted automatically, and version checks cannot wait for terminal input. The initial Homebrew bootstrap is the exception and runs its official installer interactively for confirmation and any administrator authentication. A Homebrew tap already installed on the Mac is treated as prior user approval and trusted automatically; a missing tap required by a selected tool prompts before it is added and trusted. Explicit uninstall and on-disk app-switch confirmations also require your approval.

Each tool installs from the official channel that gets new releases first. Homebrew often trails a vendor's release by a few hours to a day, so tools such as Codex, Copilot and Kimi install from npm, Spec Kit and gptme from PyPI, and Claude Code and OpenCode from their own installers. Where a tool has more than one official package, the others are alternates. `aiup channel` lists those tools, `aiup channel TOOL` shows each channel's package and latest version, and `aiup channel TOOL brew|npm|uv|vendor|default` picks one. The next `aiup only TOOL` installs from that channel and then removes the old copy; settings stay.

One setting covers every tool: `aiup channel --policy newest|keep|brew`. `newest` is the default and works as described above. `keep` updates each tool from wherever it is installed now and never moves it; new installs use the default channel. `brew` uses Homebrew wherever Homebrew has the tool and the default channel everywhere else; the next `aiup` run moves those tools and removes each old copy once the Homebrew one is in place. A pick made with `aiup channel TOOL` always wins over the policy, and `aiup channel TOOL default` hands the tool back to it. `aiup channel --policy` on its own shows the current setting.

When another channel has a newer release than the one a tool uses, the `aiup check` and `aiup` reports end with a hint such as "codex · npm has 0.163.0, Homebrew has 0.162.1 · aiup channel codex npm". It is only a hint: nothing switches until you run the command. Tools you picked a channel for, and tools under the `brew` policy, get no hint.

Official desktop apps that are not Homebrew-managed can declare a lightweight update manifest in the catalog. aiup checks that manifest against the installed bundle version first, downloads the large installer only when a newer release exists, and validates the replacement before activation. Screenpipe uses this path; aiup replaces only its app bundle and does not remove its configured settings or capture paths.

Screenpipe backups (my storage policy as of September 29, 2026): official-DMG updates retain the prior code bundle only through activation. A failed activation restores it; a successful activation deletes the redownloadable code backup. Recordings, settings and user data are not part of this backup or cleanup.

## ✨ Ground rules

<table>
<tr>
<td width="50%">

### 🔍 Removed tools stay removed
A plain `aiup` leaves removed optional catalog tools out. System package upgrades can add new dependencies.

</td>
<td width="50%">

### Administrator access

In an interactive macOS or Linux update run, aiup asks for sudo up front when needed and keeps the session active while it works. Pass `--no-sudo` to skip privileged work. Remote runs use `sudo -n`. `aiup doctor --sudo-setup` prints a sudoers snippet for unattended system updates. `aiup doctor --fix` prints steps to resolve commands that shadow each other on PATH. On Windows, start an elevated terminal for updates that need Administrator access.

</td>
</tr>
<tr>
<td>

### 🍺 Homebrew lists
Child lists show what's installed on **your Mac** plus a short recommended set. The rest of Homebrew loads only when you ask for it.

</td>
<td>

### 🔒 Inventory stays local
PATH, app bundles, and package inventory are never uploaded. Runtime and package refreshes still use the network. [Privacy →](docs/privacy.md)

</td>
</tr>
</table>

### 🔎 Software aiup finds but doesn't manage

The managed catalog is curated around reviewed install/update/remove contracts. The picker also discovers four kinds of software that are not yet managed: app bundles, global npm packages, uv tools, and user-facing PATH binaries. Those rows are clearly marked detected-only, counted by source, and kept separate from Homebrew's installed inventory. aiup has not verified an updater/remover contract for them yet, so it will not guess how to update them. Project-local dependencies, temporary `npx` downloads, and agent skills are not global installed tools. Remotion is managed as `@remotion/cli`; individual video projects still need their own matching Remotion dependencies.

<p align="center">
  <img src="site/media/aiup-list-collapsed.png" width="46%" alt="aiup overview in a 100 by 30 Terminal with collapsed categories and installed counts" />
  <img src="site/media/aiup-list-homebrew.png" width="46%" alt="Homebrew list with Raycast selected and a switch-to-Homebrew action" />
</p>

<p align="center">
  <img src="site/media/aiup-list-search.png" alt="aiup search result for Gemini with its installed version and update action" width="1020" height="618" />
</p>

## 🎛️ Keys

| Key | Action |
|---|---|
| <kbd>enter</kbd> | Toggle a category or act on the focused or selected tools |
| <kbd>tab</kbd> | Select or deselect a tool |
| <kbd>←</kbd> / <kbd>→</kbd> | Collapse / expand this category |
| <kbd>pgup</kbd> / <kbd>pgdn</kbd> | Move ten rows at a time |
| <kbd>ctrl</kbd>+<kbd>g</kbd> | Jump to a category |
| <kbd>ctrl</kbd>+<kbd>v</kbd> | Cycle through list views |
| <kbd>ctrl</kbd>+<kbd>s</kbd> | Switch between label and ID sorting |
| <kbd>ctrl</kbd>+<kbd>r</kbd> | Update the focused or selected installed tools |
| <kbd>ctrl</kbd>+<kbd>d</kbd> | Remove the focused or selected managed tools |
| <kbd>ctrl</kbd>+<kbd>o</kbd> | Open the focused tool's docs |
| <kbd>?</kbd> | Show the key guide |
| <kbd>esc</kbd> | Clear the search or close the catalog |

Type to search across categories. The overview starts with collapsed categories and shows the Updates category as checks come in. Use `aiup list --view installed` for installed software, `--view detected` for local detections, or `--category ID` to open one category. On macOS, `aiup list --category homebrew/available` opens the Homebrew extras.

## 🍺 Already installed, just not via Homebrew?

Run `aiup owners` to find out which installer manages an app or command. Use `aiup channel TOOL` to see the install channels aiup supports for that tool.

<p align="center">
  <img src="site/media/aiup-list-adopt.png" alt="macOS Terminal prompt asking whether to let Homebrew manage Raycast" width="1020" height="618" />
</p>

The screenshot shows the adoption prompt in the October 2026 macOS picker.

## 📚 What's in the catalog

The table is a dated snapshot. See the [catalog](docs/catalog.md) for the current list.

<!-- CATALOG:START -->
_**2026.11.28-05** · **294** tools in the main catalog, 233 with a Linux install target and 209 with a Windows one. Generated from `macos/aiup` and the runtime catalog export._

| | Category | What | Size | Linux | Windows |
|---|---|---|---|---|---|
| ⚙️ | **Essentials** (`infra`) | Runtimes and installers other tools need | 8 tools | 8 | 7 |
| 🤖 | **Coding assistants** (`coding-agents`) | Terminal coding agents from AI and developer tool companies | 23 tools | 23 | 23 |
| 🤝 | **Community coding agents** (`community-agents`) | Open-source and independent agents that write and edit code in the terminal | 16 tools | 16 | 16 |
| 🧰 | **Agent helpers** (`agent-tools`) | Add-ons for coding agents: usage reports, specs, memory, status lines, rules | 16 tools | 15 | 14 |
| 🖥️ | **Agent workspaces** (`workspaces`) | Desktop apps that run and manage coding agents | 15 tools | 12 | 8 |
| 🎛️ | **Agent orchestrators** (`orchestrators`) | Run several coding agents side by side, often one git worktree each | 18 tools | 13 | 6 |
| ✏️ | **Code editors** (`editors`) | Places you type code | 12 tools | 11 | 12 |
| ⌨️ | **Terminals** (`terminals`) | Places you run commands | 8 tools | 5 | 3 |
| 🧩 | **MCP tools** (`mcp`) | Tools to run, test and connect MCP servers | 18 tools | 18 | 14 |
| 🛡️ | **Sandboxes** (`sandboxes`) | Containers, VMs and sandboxes for running agents apart from your files | 16 tools | 11 | 8 |
| 🔌 | **ACP adapters** (`adapters`) | Connect agents to editors and scripts over the Agent Client Protocol | 6 tools | 6 | 6 |
| 💬 | **Chat assistants** (`chat`) | Cloud chat apps | 12 tools | 9 | 9 |
| 🌐 | **AI browsers** (`browsers`) | AI browsers, and command-line tools that let agents drive a browser | 5 tools | 3 | 4 |
| ⚡ | **Automation** (`automation`) | General-purpose agents and workflow automation | 5 tools | 4 | 5 |
| 🧠 | **Local model runtimes** (`local-ai`) | Model runtimes and servers that run on your computer | 22 tools | 12 | 8 |
| 💻 | **Local model apps** (`local-apps`) | Desktop apps for running models on your computer | 15 tools | 6 | 7 |
| 🎙️ | **Voice and dictation** (`voice`) | Dictation, transcription, meeting notes and speech | 24 tools | 9 | 10 |
| 🎨 | **Image and video AI** (`image-gen`) | AI apps and tools that generate or edit images and video | 6 tools | 3 | 1 |
| 🎬 | **Creative apps** (`media`) | Editors and recorders for video, images, audio and 3D, where AI is not the main feature | 12 tools | 12 | 12 |
| 🎞️ | **Media tools** (`media-tools`) | Command-line tools for converting and downloading media | 6 tools | 6 | 6 |
| 🔧 | **AI utilities** (`llm-utils`) | Command-line LLM tools, and converters that turn files into text for models | 15 tools | 15 | 15 |
| 🛠️ | **Developer tools** (`dev-utils`) | Development, search, data, and deployment utilities | 16 tools | 16 | 15 |
| 🍺 | **Other packages** (`homebrew`) | Homebrew extras outside the managed catalog, plus a short recommended list | your Mac + recommended |  |  |
<!-- CATALOG:END -->

Full list → **[docs/catalog.md](docs/catalog.md)** · Homebrew → **[docs/homebrew.md](docs/homebrew.md)**

These totals count curated manifest entries. They exclude local inventory and Homebrew recommendations. Contributors refresh the public catalog files and the Catalog tools metric in `showcase.json` with `aiup catalog --sync-docs`. See [public catalog facts](docs/public-catalog-facts.md).

Research notes → **[2026-10-14 catalog review](docs/catalog-review-2026-10-14.md)** · **[catalog research](docs/catalog-research.md)** · **[dated 83-entry accuracy audit](docs/catalog-accuracy-2026-08-25.md)** · TUI review → **[layout and navigation](docs/tui-research.md)**

## 🧰 What aiup needs

| Need | Why |
|---|---|
| macOS 14+ | Apple silicon and Intel release builds |
| Linux with glibc 2.31+ | ARM64 and x86-64 release builds |
| Windows x64 | Native Windows release build |
| Platform package managers | aiup calls the manager for the updates you run, such as Homebrew on macOS |
| SSH | Fleet needs SSH access to each remote computer |

The native binary and its catalog require no Bash, Python, or `fzf`. Individual tools can have their own dependencies.

## 🗺️ Status

Release `2026.12.12-01` is the cutover to native Rust on all three platforms. The site media shows the October 2026 macOS catalog. See **[current status](docs/status.md)** and the [release history](CHANGELOG.md).

| Area | Status |
|---|---|
| 🍎 macOS | macOS 14+, Apple silicon and Intel |
| 🌐 Site | [aiup.neuman.dev](https://aiup.neuman.dev) |
| 🐧 Linux | ARM64 and x86-64 |
| 🪟 Windows | x64 |

## Everyday commands

| Command | What it does |
|---|---|
| `aiup welcome` | First-run guide with cleanup choices and readable command examples |
| `aiup attention` | Missing/moved apps, last-run problems, duplicate commands and ownership gaps with next steps |
| `aiup plan` / `aiup plan --all` | Compact/full action preview; no package changes. Runs a read-only check first, so each tool with an update gets its own card with its release notes. Shows self-updated apps and apps that must be quit first; download sizes remain updater-dependent |
| `aiup owners` | Local installation ownership, paths and maintenance guidance; observations persist locally |
| `aiup duplicates` | Active PATH selection, other distinct copies and bounded direct-reference review; never automatically removes duplicates |
| `aiup channel [TOOL [brew\|npm\|uv\|vendor\|default]]` | Lists tools with more than one install channel, shows a tool's channels and latest versions, or picks the one it installs from |
| `aiup channel --policy [newest\|keep\|brew]` | Shows or sets the install channel policy for every tool without a pick |
| `aiup resume` | Retries pending, deferred, cancelled or failed tools (newest saved result per tool, across all retained runs), rechecking current state; never installs |
| `aiup settings cleanup auto` / `review` | Automatic cleanup or review-first mode; exclusions also accept `bc:`/`bf:` IDs |
| `aiup cleanup history` | Cleanup results from retained structured run history |
| `aiup --plain welcome` | Colorless guidance; statuses remain readable without color |

Also in `aiup help`: `aiup install` (pick tools to install), `aiup preview <tool>`, `aiup docs --print <tool>` (print the URL instead of opening it), `aiup preferences`, `aiup group remove NAME`, `aiup list --detected` (print the local inventory table), `aiup catalog --markdown` or `--contracts`, and `aiup version`. `uninstall` is another name for `remove`, and `home` and `open` are other names for `docs`.

Normal terminal runs show the guide once, numbered progress and elapsed time. Ctrl-C stops the command that is running, skips the tools not reached yet and still prints the results. The interrupted tool is recorded as `cancelled` and the rest as pending, so `aiup resume` reruns them. A download starts over; it does not continue from where it stopped. Existing provider updaters determine download behavior. aiup never replaces an open app: it defers that update until you quit the app, then `aiup resume` finishes it. Apps that update themselves (Claude, ChatGPT and other `auto_updates` casks) report `self-updated` (`current (self-updated)` in `aiup check`) when they are already at or past Homebrew's version, and aiup skips the Homebrew download. Guidance wraps to the terminal width, using the picker palette when colors are enabled.

## Apps removed with AppCleaner

In the default automatic cleanup mode, a normal `aiup` run finishes Homebrew uninstall for confirmed missing apps and reports **cleaned**. Holds and exclusions still apply; `--dry-run` only plans the action. `aiup list` and `aiup check` do not remove anything.

`aiup cleanup homebrew` previews Homebrew apps whose explicitly recorded app destinations are all missing. To finish one uninstall, use `aiup cleanup bc:alt-tab --apply` (substitute the displayed name). aiup checks again immediately before invoking Homebrew's forced cask uninstall. This runs normal uninstall hooks, never `--zap`; it does not delete Homebrew metadata directly. Apps with incomplete destination metadata, partially present multi-app installations, and broken symlinks are not cleanup candidates. Preview is the default; bulk apply is not supported. `brew cleanup` remains a separate cache/old-version operation.

aiup remembers bundle identities observed at their installed locations, scans common app folders, and checks Spotlight for known identities before considering a missing app removed. A matching moved/renamed app is left for review, not cleaned or reinstalled. Unindexed locations, inaccessible folders and apps removed before their identity was ever observed limit what can be established; use review mode when automatic cleanup is unsuitable. These checks do not establish that every copy anywhere on disk has been found.

## Documentation map

| Need / keywords | Open |
|---|---|
| Every doc, dated reviews | [docs/README.md](docs/README.md) |
| Install, PATH, offline, uninstall | [docs/install.md](docs/install.md) |
| Linux or Windows install, privileges, state | [linux/README.md](linux/README.md) · [windows/README.md](windows/README.md) |
| How the Linux and Windows version is built | [docs/cross-platform-design.md](docs/cross-platform-design.md) |
| Catalog entries and counts | [docs/catalog.md](docs/catalog.md) · [public catalog facts](docs/public-catalog-facts.md) |
| Homebrew, taps, adoption | [docs/homebrew.md](docs/homebrew.md) |
| Privacy and network boundaries | [docs/privacy.md](docs/privacy.md) |
| Scope, version, next work | [docs/status.md](docs/status.md) |
| JSON, exit status, export and import | [docs/scripting.md](docs/scripting.md) |
| Your own recipes for tools outside the catalog | [docs/recipes.md](docs/recipes.md) |
| Update notifications, cron, launchd | [docs/notify.md](docs/notify.md) |
| Contribute, report a bug, security | [CONTRIBUTING.md](CONTRIBUTING.md) · [SUPPORT.md](SUPPORT.md) · [SECURITY.md](SECURITY.md) |
| Release history | [CHANGELOG.md](CHANGELOG.md) |

```mermaid
graph LR
  RD[README] --> DX[docs/README]
  RD --> IN[install]
  RD --> CT[catalog]
  RD --> PV[privacy]
  RD --> ST[status]
  DX --> SC[scripting]
  DX --> HB[homebrew]
  DX --> NT[notify]
  DX --> DR[dated reviews]
  RD --> CO[CONTRIBUTING]
```

## 📜 License

[MIT](LICENSE) · [Contributing](CONTRIBUTING.md) · [Security](SECURITY.md) · [Support](SUPPORT.md) · [travisjneuman/aiup](https://github.com/travisjneuman/aiup)
