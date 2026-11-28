# Privacy and scanning

aiup is a local-inventory catalog. Inventory data never leaves the machine it runs on, but normal public execution and software maintenance do make clearly bounded network requests.

## What a scan reads

All of this stays on the machine:

- `PATH` and `command -v`
- Homebrew `brew list --formula` / `brew list --cask` (if Homebrew is installed)
- App bundles in `/Applications` and `~/Applications`
- A few well-known user prefixes used by vendor CLIs (`~/.local/bin`, `~/.grok/bin`, `~/.warp`, `~/.hermes`, `~/.opencode`)
- aiup's own state under `~/.local/share/aiup`

The interactive catalog also builds a local-only inventory of app bundle identifiers/display names/versions, global npm package names/versions, uv tool names/versions, and executable names/paths in user-facing prefixes. These records are written to `inventory-index.tsv` only to render the picker and `aiup inventory`; they are never uploaded. The inventory is cached locally for five minutes and can be rebuilt with `aiup inventory --refresh`.

## What a scan does not do

- No telemetry
- No account
- No upload of the inventory
- No upload or network lookup containing the local inventory
- No background telemetry or account profile

## Network requests

The network lanes are separate:

1. **Launcher refresh:** a public installation requests the small release pointer from `raw.githubusercontent.com` before every invocation, and downloads the runtime and catalog manifest only when a new release is published. Those requests do not contain the local inventory. If a request fails or a download fails validation, aiup runs the last validated release. An explicit `AIUP_SOURCE_PATH` development run skips this refresh.
2. **Homebrew and vendor maintenance:** actions that inspect remote versions, install, or update software may contact Homebrew, npm registries, PyPI, GitHub releases, or the selected vendor's documented metadata/download endpoints. `aiup check` and the picker's update preview ask each installed tool's own release source for its newest version (one request per tool, naming only that tool's package or channel), and refresh Homebrew's package metadata when it is older than 15 minutes. `aiup check` and `aiup plan` also look up release notes for each tool that has an update: the project's GitHub repository comes from its docs link, or from the npm registry or PyPI record of that package, and aiup asks the GitHub API (without a login) for the matching release. Each answer is cached per version, so a version is looked up once; `AIUP_RELEASE_NOTES=0` skips these requests. Before an npm update, aiup reads the registry records of the installed and the new version to compare their provenance (`AIUP_NPM_PROVENANCE_CHECK=0` skips that). When `gh` is installed and signed in, Homebrew checks bottle attestations through GitHub with that sign-in (`AIUP_BREW_ATTESTATIONS=0` turns it off). `aiup notify` makes the same requests as a check, without the release notes. These requests are made only by the relevant action; their remote services have their own logging and privacy policies.
3. **System updates:** On macOS, Apple's `softwareupdate` contacts Apple Software Update servers to list and download updates. On Windows, the built-in Windows Update Agent lists pending updates from the configured source, such as Windows Update servers. Downloads during an update run require elevation. On Linux, `fwupdmgr refresh` fetches firmware metadata from configured fwupd remotes, such as the Linux Vendor Firmware Service (LVFS). Each request goes through the platform's own updater.
4. **User-opened links:** `aiup docs` or the picker docs key opens a catalog URL. A detected-only item opens a Google search only after the user deliberately chooses that action. Merely scanning local inventory does not open those links.

The aiup CLI itself does not require an aiup account or upload local inventory to an aiup server. Individual catalog tools may require their own accounts.

## State files (macOS)

| Path | Purpose |
|---|---|
| `~/.local/share/aiup/methods/` | Last known install method per tool |
| `~/.local/share/aiup/generations/<id>/aiup` | Runtime of a validated release; generations other than the current one and any less than a day old are pruned |
| `~/.local/share/aiup/generations/<id>/manifest.tsv` | Catalog paired with that generation's runtime; never mixed across generations |
| `~/.local/share/aiup/generations/<id>/release` | Commit of the published release this generation came from |
| `~/.local/share/aiup/current-generation` | Atomically replaced pointer selecting the active pair after refresh |
| `~/.local/share/aiup/previous-generation` | Records which release was active before the current one; that release itself is not kept |
| `~/.local/share/aiup/launcher-notice.stamp` | Limits the reinstall notice for pre-release launchers to once a day |
| `~/.local/share/aiup/brew-metadata.stamp` | When aiup last refreshed Homebrew's package metadata for a check |
| `~/.local/share/aiup/available-versions/` | Short-lived cache of each installed tool's newest release; hidden temporaries older than an hour are swept |
| `~/.local/share/aiup/activation.lock` | Short-lived process-owned serialization record for finalization, pointer replacement, and exact retention cleanup |
| `~/.local/share/aiup/npm/` | Isolated npm prefix for Node CLIs |
| `~/.local/share/aiup/npm-prefix` | npm's global prefix, reused until npm, its config files or prefix variables change |
| `~/.local/share/aiup/fzf-expanded` | Which catalog categories are expanded |
| `~/.local/share/aiup/catalog-index.tsv` | Last scan of the main catalog |
| `~/.local/share/aiup/brew-index.tsv` | Last scan of Homebrew extras |
| `~/.local/share/aiup/inventory-index.tsv` | Last local-only inventory of un-managed apps and CLIs |
| `~/.local/share/aiup/inventory-cache.meta` | Timestamp and local source fingerprint for the inventory cache |
| `~/.local/share/aiup/release-notes/` | Release-note summary and link per tool, kept per version |
| `~/.local/share/aiup/notify-last.txt` | The list of updates `aiup notify` last told you about |
| `~/.local/share/aiup/pnpm-store-prune.stamp` | When aiup last pruned pnpm's package store (once a day at most) |
| `~/.local/share/aiup/list-query` / `list-category` | Last picker query and selected category, stored locally to resume navigation |

These are local cache, not a cloud profile.

## Linux and Windows

aiup on Linux and Windows is new, and so far it has run on Arch Linux, Windows 11 and Windows Server 2022. Its scan stays on the machine the same way: it reads `PATH`, asks the package managers that are installed which catalog tools they have, and reads aiup's own state. Nothing is uploaded. The network lanes above apply, with that system's package managers in place of Homebrew.

A plain run on Linux and Windows also covers the packages you installed with npm, pnpm, bun, uv, pipx, cargo, go, gem, rustup and mise (see `aiup settings extras`). To find their newest versions it asks each package registry, such as registry.npmjs.org, pypi.org, crates.io, proxy.golang.org and rubygems.org, about those package names, or runs the manager's own update command, which does the same. aiup does not ask proxy.golang.org about Go modules your GOPRIVATE or GONOPROXY settings name, or when GOPROXY is off, direct, or another proxy. For npm globals with no recorded source, aiup also asks registry.npmjs.org whether your installed version is published before it updates one. `aiup settings extras MANAGER off` stops a lane and its requests.

The launcher lane works like the macOS one. Every run requests the release pointer, `main/macos/release`, from `raw.githubusercontent.com`. Only when it names a new commit does the launcher download `runtime/FILES` and the files it lists from that commit. Those requests carry nothing about the computer. [linux/README.md](../linux/README.md) and [windows/README.md](../windows/README.md) describe it in full.

State is split by kind of file:

| Folder | Linux | Windows | Holds |
|---|---|---|---|
| config | `${XDG_CONFIG_HOME:-~/.config}/aiup` | `%LOCALAPPDATA%\aiup\config` | `preferences.json`, `channels.tsv` |
| data | `${XDG_DATA_HOME:-~/.local/share}/aiup` | `%LOCALAPPDATA%\aiup\data` | Release generations, the launcher, the npm prefix, install methods |
| state | `${XDG_STATE_HOME:-~/.local/state}/aiup` | `%LOCALAPPDATA%\aiup\state` | Run logs and history, `notify-last`, the last picker query and category, expanded categories |
| cache | `${XDG_CACHE_HOME:-~/.cache}/aiup` | `%LOCALAPPDATA%\aiup\cache` | Scan indexes, newest-version cache, release notes, downloads, compiled Python |
| run | `$XDG_RUNTIME_DIR/aiup` when it's yours with mode 700, otherwise `<cache>/run` | `%LOCALAPPDATA%\aiup\cache\run` | Picker sessions and the fzf socket |

`AIUP_STATE_DIR` puts all five under one folder. On Linux aiup makes these folders mode 700. On both systems it refuses state paths that are symlinks.

## Local run history

Update runs save private logs and structured version/result records under the AIUP state directory. `aiup history` and `aiup logs` read them locally; nothing is uploaded. While a run updates npm and uv tools in background lanes, their output goes to a private `<log>.lanes` folder and is merged into the run log, then the folder is removed. The latest 20 completed runs are retained by default, with active and recent legacy runs protected. Logs can contain provider output and local paths. See the README for `AIUP_LOG_LIMIT` and per-tool log access. `aiup fleet` keeps each computer's output from the newest fleet run in its own fleet log. Those lines are cleaned of terminal codes and control characters, and the user and password in a URL, `Authorization` values and common token shapes (GitHub, GitLab, `sk-` API keys, npm, Slack and AWS access key IDs) are replaced with `***` before they are shown, saved or cut to length. On macOS and Linux the fleet log folder is mode 700 and each fleet log mode 600, and a fleet log stops at 16 MiB. See [fleet](fleet.md).

## Local preferences and diagnostics

`preferences.json` stores local choices like tool exclusions, hold dates, named groups and update settings. `aiup export` can save installed catalog tools, packages you installed yourself that no catalog tool covers, and portable preferences to a new file you name. aiup never uploads the export. See [scripting](scripting.md) for what it includes. `doctor`, `coverage` and `project` display local installation and dependency information. Project inspection requires an explicit directory and executes no scripts. New history records include per-tool durations.
