# Contributing to aiup

aiup accepts focused fixes, documentation improvements, and evidence-backed catalog/tool requests for the native Rust CLI and TUI across macOS, Linux, and Windows. Broad redesigns, new hosted services, and CI changes need a separate project decision before implementation.

## Before opening a pull request

1. Open or reference an issue when the change alters catalog lifecycle behavior, adds a tool, or changes an installer/remover contract.
2. Keep the native Rust implementation in `src/` (embedded catalog build logic lives in `build.rs`). Keep `macos/catalog/manifest.tsv` as the source of truth for catalog categories, entries, lifecycle, and macOS targets; `catalog/platforms.tsv` for Linux and Windows targets; and `catalog/tool-meta.tsv` for aliases, command names, and metadata.
3. Treat unknown local detections as detected-only until an update and removal contract is reviewed.
4. Never add telemetry, upload local inventory, pass Homebrew `--zap`, delete files in `~/Library`, or promise universal settings preservation. On macOS and Linux, interactive runs may request `sudo` up front when privileged system updates are needed (`--no-sudo` skips them, and non-interactive/remote runs use `sudo -n`). On Windows, never elevate silently.
5. Keep macOS app cleanup strictly bounded: `aiup cleanup homebrew` is bulk preview only, applying cleanup is single `bc:<name> --apply` only, and `~/Library` is never deleted.

## Refresh public catalog facts and review the change

When catalog source files change, run the native sync command once from the repository root after edits finish and review its diff:

```bash
aiup catalog --sync-docs
git diff
```

This updates `docs/catalog.md`, `site/catalog.json`, and the `Catalog tools` metric in `showcase.json` from the local catalog source. Include the updated files in the same commit as the catalog edit. Do not hand-copy counts or run a second export just to re-check it. See [public catalog facts](docs/public-catalog-facts.md).

The project validates changes by review. Describe what you changed and reviewed in your pull request, and keep source review separate from runtime evidence.

## Pull requests

Keep the diff scoped and explain behavior, safety boundaries, and any known limitations. Do not include personal paths, machine names, credentials, private logs, local inventory, or unrelated formatting changes.

For a bug, use the [bug report form](https://github.com/travisjneuman/aiup/issues/new?template=bug.yml). For a catalog candidate, use the [catalog/tool request form](https://github.com/travisjneuman/aiup/issues/new?template=catalog-tool.yml). Security vulnerabilities follow [`SECURITY.md`](SECURITY.md), not public issues.

## Catalog admission and coverage quality

Before adding a managed tool, supply its official source, plain-language purpose, category, supported OS/architecture, and installation owner. Review detection, version evidence, update, removal, app-close behavior, and dependencies together. Detection alone is not an updater contract. Mark unsupported operations as manual or unavailable; never imply full lifecycle support from a name match. Avoid duplicate aliases for the same installation and distinguish project packages from global tools. Regenerate public catalog files once with `aiup catalog --sync-docs`.

The catalog carries only maintained software. Remove an entry when its project is archived, declared unmaintained or end of life, or has shipped no release and no code change for more than a year; name a maintained successor when one exists. Prefer the official channel that publishes new releases first when multiple official packages exist.

Never add Playwright, `playwright-core`, Puppeteer, Selenium, or any tool whose install pulls them in. See [catalog research](docs/catalog-research.md).

## Releases (maintainers)

Native binaries ship through GitHub Releases, signed with the maintainer's local Ed25519 key.

1. Run `scripts/bump-version YYYY.MM.DD-NN`. It updates `# aiup-runtime-version:` in `macos/catalog/manifest.tsv` and `catalog/platforms.tsv`. `build.rs` verifies that both agree and embeds the version into the binary at compile time.
2. Move `CHANGELOG.md` Unreleased entries under the new version, and update `docs/status.md` if product scope changed.
3. Commit and push.
4. Run `scripts/release-v2 --publish` to build stripped multi-architecture binaries locally (plus an optional configured Windows build host), write `release-v2.json` and `SHA256SUMS`, sign `SHA256SUMS.sig` with Ed25519, and publish the GitHub Release (`vYYYY.MM.DD-NN`).
