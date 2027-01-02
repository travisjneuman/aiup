# Privacy and scanning

aiup is a local-first tool manager. Local inventory never leaves the computer it runs on, while explicit self-updates, version checks, and package operations make bounded network requests.

## What a scan reads

All of this stays on your computer:

- `PATH` and resolved executable locations
- Installed package inventories from available local package managers (for example Homebrew Cellar/Caskroom, apt, pacman, dnf, zypper, Flatpak, Snap, winget, Scoop, Chocolatey, npm, pnpm, bun, uv, pipx, cargo, go, gem, rustup, and mise)
- App bundles in `/Applications` and `~/Applications` on macOS
- Known user binary prefixes used by vendor CLIs (such as `~/.local/bin`, `~/.grok/bin`, `~/.opencode`, and `~/.hermes`)
- aiup's own local state and cache directories

Inventory data is used only to render `aiup list`, `aiup inventory`, `aiup owners`, `aiup duplicates`, `aiup doctor`, `aiup coverage`, and update plans. It is never uploaded.

## What aiup does not do

- No telemetry or usage analytics
- No user account or cloud profile
- No upload of local inventory or PATH data
- No background daemon or scheduled agent installed on your behalf

## Telemetry in other tools

aiup collects no usage analytics. When aiup invokes `brew`, `pwsh`/`powershell`, `vercel`, `rtk`, `cua-driver`, or `blender-mcp`, it sets each tool's documented telemetry opt-out environment variable for that child process. After a managed install, update, or channel switch, it also tries to save the following settings for your user account (tracked in [`catalog/telemetry.tsv`](../catalog/telemetry.tsv)). If aiup warns that it couldn't save a setting, use the command below with the intended copy of the tool.

| Tool | Supported channel | Manual opt-out |
| --- | --- | --- |
| [Vercel CLI](https://vercel.com/docs/cli/telemetry) | aiup's npm prefix | Set `VERCEL_TELEMETRY_DISABLED=1` in your environment and run `vercel telemetry disable` |
| [Kiro CLI](https://kiro.dev/docs/cli/reference/settings/) | Homebrew cask, AUR, Scoop, or official install script | `kiro-cli settings telemetry.enabled false` |
| [Homebrew](https://docs.brew.sh/Analytics) | Homebrew's own update, official installer, or AUR `brew-git` | `brew analytics off` (or `HOMEBREW_NO_ANALYTICS=1`) |
| [Cua Driver](https://github.com/trycua/cua/tree/main/libs/cua-driver) | Any managed channel | `cua-driver telemetry disable` |
| [cmux](https://github.com/manaflow-ai/cmux) | Any managed channel (macOS) | `defaults write com.cmuxterm.app DisableTelemetry -bool true` |
| [Go](https://go.dev/doc/telemetry) | Any managed channel | `go telemetry off` |
| [RTK](https://github.com/rtk-ai/rtk) | Any managed channel | Set `RTK_TELEMETRY_DISABLED=1` and run `rtk telemetry disable` |
| [Atuin](https://docs.atuin.sh/configuration/config/) | Any managed channel | Set `update_check = false` at the top level of Atuin's `config.toml` |

For tools that only support environment opt-outs ([PowerShell](https://learn.microsoft.com/en-us/powershell/module/microsoft.powershell.core/about/about_telemetry) `POWERSHELL_TELEMETRY_OPTOUT=1` and [Blender MCP](https://github.com/ahujasid/blender-mcp) `DISABLE_TELEMETRY=true`), aiup logs the variable to set in your shell or MCP configuration.

Except for Cua Driver, aiup skips bulk upgrades and system updates; for Vercel, Kiro, and Homebrew, it also skips unlisted channels and custom updaters. It can also fail to locate the expected executable, for example with multiple Homebrew installations. A failed opt-out raises a warning even if the package installed. These settings don't cover other tools or guarantee what an installer sends before the setting takes effect.

## Network requests

The network lanes are separate:

1. **Self-update (`aiup self-update` / `aiup self-update --check`):** Normal runs do not phone home or check for self-updates automatically. Only when you run `aiup self-update` does aiup fetch `release-v2.json`, `SHA256SUMS`, and `SHA256SUMS.sig` from GitHub Releases, verify the Ed25519 signature and SHA-256 digests, and download the matching release archive when installing an update. Those requests carry no local inventory.
2. **Package managers and version checks:** `aiup check`, `aiup plan`, `aiup list` update lookups, and update runs contact the relevant package registries or release sources (such as Homebrew's JSON API or `brew outdated`, npm registry, PyPI, crates.io, Go proxy, RubyGems, GitHub Releases, or documented vendor endpoints). Each check asks only about the relevant package or tool.
   - **Release links:** `aiup check` and `aiup plan` can look up a GitHub release link without a GitHub login and cache it locally in `release-notes.json` for one hour. `AIUP_RELEASE_NOTES=0` skips these lookups. `aiup notify` skips release-note lookups.
   - **npm provenance:** Before updating an npm package, aiup reads npm registry metadata for the installed and target versions to check whether provenance was dropped. `AIUP_NPM_PROVENANCE_CHECK=0` skips this check.
   - **Homebrew attestations:** When `gh` is installed and signed in, aiup enables `HOMEBREW_VERIFY_ATTESTATIONS=1` for formula operations (`AIUP_BREW_ATTESTATIONS=0` disables it).
   - **Go private modules:** aiup respects `GOPRIVATE`, `GONOPROXY`, and `GOPROXY` settings and skips `proxy.golang.org` for private modules.
   - **Package lanes:** `aiup settings extras MANAGER off` stops a package lane and its network requests.
3. **System updates:** On macOS, Apple's `softwareupdate` contacts Apple Software Update servers and `mas` contacts the Mac App Store. On Linux, distro package managers contact configured distro mirrors and `fwupdmgr` contacts configured fwupd remotes (such as LVFS). On Windows, the built-in Windows Update Agent contacts the configured Windows Update source.
4. **User-opened links:** `aiup docs TOOL` or `ctrl+o` in `aiup list` opens the catalog's documentation URL for that tool only when you trigger it. Scanning local inventory never opens URLs.

Individual catalog tools and upstream package registries have their own logging, account, and privacy policies.

## Local state layout

All state files stay on your computer. On macOS and Linux, aiup creates its private state directories with mode `0700` and private files with mode `0600`, and refuses symbolic links at state paths.

| Area | macOS | Linux | Windows | Holds |
| --- | --- | --- | --- | --- |
| config | `~/.local/share/aiup` | `${XDG_CONFIG_HOME:-~/.config}/aiup` | `%LOCALAPPDATA%\aiup\config` | `preferences.json`, `channels.tsv`, `recipes.conf`, `recipes-approved.json`, `fleet-hosts` |
| data | `~/.local/share/aiup` | `${XDG_DATA_HOME:-~/.local/share}/aiup` | `%LOCALAPPDATA%\aiup\data` | Isolated `npm/` prefix |
| state | `~/.local/share/aiup` | `${XDG_STATE_HOME:-~/.local/state}/aiup` | `%LOCALAPPDATA%\aiup\state` | `logs/`, `fleet/`, `runs/`, `npm-links/` (macOS and Linux), `inventory-seen.json`, `observed-bundles.json`, `notify-last.txt`, `pnpm-store-prune.stamp` |
| cache | `~/.local/share/aiup/cache` | `${XDG_CACHE_HOME:-~/.cache}/aiup` | `%LOCALAPPDATA%\aiup\cache` | `available-versions.json`, `release-notes.json`, `http-etag/`, macOS `runs/` |
| runtime | `~/.local/share/aiup/cache/runtime` | `$XDG_RUNTIME_DIR/aiup` (if owned and mode 700, else `<cache>/run`) | `%LOCALAPPDATA%\aiup\cache\run` | Transient runtime locks and session state |

Setting `AIUP_STATE_DIR` moves aiup's directories under that root.

## Local run history and fleet logs

Update runs save private logs (`update-<stamp>.<hex>.log`) and structured run records (`update-<stamp>.<hex>.log.json`) under the logs directory. `aiup history` and `aiup logs` read them locally; nothing is uploaded. The latest 20 completed runs are retained by default (`AIUP_LOG_LIMIT=1..100` overrides). Active runs and recent legacy logs are protected.

`aiup fleet` saves each computer's output from the newest fleet run in the `fleet/` directory. Lines are stripped of terminal escape sequences and control characters, and URL credentials, `Authorization` values, and common token patterns (GitHub, GitLab, `sk-` API keys, npm, Slack, and AWS access key IDs) are redacted to `***` before being displayed, saved, or truncated. On macOS and Linux, the fleet directory is mode `0700` and each log is mode `0600`. Each fleet log caps at 16 MiB. See [fleet](fleet.md).

## Local preferences, exports, and diagnostics

`preferences.json` stores local exclusions, hold dates, named groups, and update settings. `aiup export` saves installed catalog tools, package-lane names, and portable preferences to a file you choose (never uploaded, never overwrites an existing file). `aiup doctor`, `aiup coverage`, and `aiup project` read local files only; `aiup project` reads declared npm dependencies in `package.json` and runs no scripts.
