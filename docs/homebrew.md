# Homebrew

Homebrew is how many catalog items install on macOS (and optionally via Linuxbrew for formulae on Linux). It is not the whole catalog.

## Inventory and version lookups

On macOS, aiup reads installed formulae from Homebrew's Cellar (falling back to `brew list --versions --formula`) and installed casks from the Caskroom. To check latest versions, aiup reads Homebrew's JSON API (cached locally with ETags) and falls back to `brew outdated --json=v2` for packages not covered by the main API, such as third-party taps.

Homebrew's catalog can trail a vendor's own release by a few hours or a day. Tools that aiup installs through npm, PyPI (`uv`), or a vendor installer are checked against those upstream sources instead.

To move a catalog tool to or from Homebrew when both channels exist, use `aiup channel`:

```bash
aiup channel TOOL brew            # prefer Homebrew for this tool
aiup channel TOOL default         # return to the default channel
aiup channel --policy brew        # prefer Homebrew wherever available
aiup channel --policy keep        # keep each tool on its current channel
aiup channel --policy newest      # return to the default policy
```

A per-tool pick always wins over the policy. The next `aiup only TOOL` uses the selected channel.

## Downloads, lanes, and cache cleanup

Before Homebrew upgrades run, aiup prefetches the outdated formulae and casks it is about to upgrade with `brew fetch`. Open apps, self-updated apps, and held or excluded tools are skipped. Set `AIUP_BREW_PREFETCH=0` to disable prefetching.

User-space package lanes can run concurrently where safe (`AIUP_PARALLEL=0` runs everything sequentially).

After a plain update run, when `cleanup` is set to `auto` (the default) and `AIUP_CLEANUP_CACHES` is not `0`, aiup runs `brew cleanup --prune=all` to clear old downloads and superseded versions. It skips cleanup if another `brew` process is running. Set `AIUP_CLEANUP_CACHES=0` or `aiup settings cleanup review` to skip post-update cache cleanup.

## Bottle attestations

Homebrew can verify signed build attestations for bottles using the GitHub CLI (`gh`). When `gh` is installed and signed in (`gh auth status` succeeds), aiup enables `HOMEBREW_VERIFY_ATTESTATIONS=1` for formula installs and upgrades. Without `gh` or a sign-in, it stays off so Homebrew does not try to install `gh` automatically. Set `AIUP_BREW_ATTESTATIONS=0` to disable this behavior, or set `HOMEBREW_VERIFY_ATTESTATIONS` yourself and aiup preserves your value.

## Homebrew extras in `aiup list`

On macOS, installed Homebrew packages outside the main catalog appear under two categories in `aiup list`:

- **Homebrew apps** (`homebrew/casks`): installed Homebrew casks not already in a main catalog category
- **Homebrew formulae** (`homebrew/formulae`): installed Homebrew formulae not already in a main catalog category

These categories show what is installed on your Mac. You can filter directly with `aiup list --category homebrew/casks` or `aiup list --category homebrew/formulae`.

## Apps that update themselves

Many desktop apps update in place, so the installed `.app` bundle moves ahead of the version Homebrew recorded in the Caskroom. Before upgrading a cask, aiup reads the bundle's `CFBundleShortVersionString` (and `CFBundleVersion`) and compares it with Homebrew's version:

- **App at or past Homebrew's version:** reported as `self-updated`. aiup skips the Homebrew download and never downgrades a newer app bundle.
- **App older than Homebrew's version:** Homebrew upgrades it normally.
- **Version could not be confirmed:** deferred so an unchecked upgrade does not run.

`aiup explain TOOL` shows the live version and Homebrew's recorded version.

## Open apps are never replaced

`brew upgrade` quits a running app before replacing it. aiup checks whether a process is running from inside the app bundle first. If the app is open, aiup defers that update until you close the app and run `aiup resume` (or `aiup`).

## Cleanup boundaries

aiup keeps Homebrew removal and cleanup narrowly scoped:

- `aiup remove TOOL` runs Homebrew's standard `brew uninstall` without `--zap`.
- `aiup cleanup homebrew` is **bulk preview only**. It lists observed Homebrew casks whose app bundle is missing from disk. Bulk `--apply` is not supported.
- Applying cleanup is **single `bc:<name> --apply` only** (for example `aiup cleanup bc:alt-tab --apply`), which re-checks before finishing the Homebrew uninstall without `--zap`.
- aiup never passes `--zap` and never deletes files in `~/Library`.
- `aiup cleanup history` reads recorded cleanups from retained run history and does not take `--apply`.
- `aiup list` and `aiup check` never remove anything.
