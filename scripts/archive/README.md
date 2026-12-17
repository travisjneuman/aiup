# Archived scripts

These scripts are kept for provenance. Nothing in the repo calls them.

## `capture-media`

`capture-media` made the 2026-08-26 media set. It ran `macos/aiup list`
against the public capture fixture inside a virtual PTY, parsed the output
stream, and drew each state into an image with a reproduced macOS Terminal
frame at 2016×1208 pixels (100×30 cells at 2× scale). It then built the GIF,
copied the six files into `site/media`, and wrote a schema 3 manifest with font
hashes, palette evidence, and a PTY layout matrix.

That set's manifest is kept at
[`docs/media/archive/capture-manifest-2026-08-26.json`](../../docs/media/archive/capture-manifest-2026-08-26.json).
The script's `--check` mode validates against that schema 3 format, so it fails
on the current schema 4 manifest.

Do not run it. A normal run writes straight into `docs/media` and `site/media`,
so it would replace the real Terminal captures with rendered ones. It also
resolves its paths as if it still lived in `scripts/`, so from this folder it
points at the wrong places.

The October 2026 media set came from a real Terminal window captured with
`capture-terminal-media` (archived below). Published media now lives only in
[`site/media/`](../../site/media/); see [`docs/media/README.md`](../../docs/media/README.md)
for provenance and capture notes.

## `capture-terminal-media`

`capture-terminal-media` captured the 2026-10-14 Terminal screenshots and
assembled the GIF from the retired v1 `macos/aiup list` (`fzf`) picker against
`scripts/fixtures/capture`. Its capture step requires deleted `macos/aiup`,
`fzf`, and `AIUP_CAPTURE_FIXTURE_DIR` (unused in Rust v2), and its assembler
writes to the removed `docs/media/` asset path and tells you to mirror files
with `scripts/sync-public-docs`.

Do not run it. Its manifest record stays at
[`docs/media/capture-manifest.json`](../../docs/media/capture-manifest.json).
For future v2 media captures, build a capture workflow for the native Rust
`aiup list` TUI that writes directly to [`site/media/`](../../site/media/) and
updates [`docs/media/README.md`](../../docs/media/README.md) and
[`docs/media/capture-manifest.json`](../../docs/media/capture-manifest.json).

## `benchmark-aiup-tui-closure`

`benchmark-aiup-tui-closure` timed the 2026-08-27 v1 TUI regression closure by
comparing historical commit `8c25e1e:macos/aiup` against `macos/aiup`, using
`__tui-test-context`, `AIUP_TUI_TESTING`, a mock `fzf`, and the v1 Python
`fast-helper.py` session helper. Both `macos/aiup` and the v1 session protocol
were retired with v1.

Do not run it. Its historical record lives in
[`docs/tui-performance-regression-closure-2026-08-27.md`](../../docs/tui-performance-regression-closure-2026-08-27.md).
The current interactive catalog is the compiled Rust TUI under `src/tui/`.

## `check-catalog-contracts`

`check-catalog-contracts` ran the deleted `macos/aiup` Bash runtime with the
v1 implementation of `catalog --contracts`, parsed `AIUP_VERSION` from
`macos/aiup`, and asserted historical v1 catalog contract fields.

Do not run it. In v2, `build.rs` verifies `# aiup-runtime-version:` agreement
between `macos/catalog/manifest.tsv` and `catalog/platforms.tsv` at compile
time, and `aiup catalog --sync-docs` (or [`scripts/sync-public-docs`](../sync-public-docs))
refreshes `docs/catalog.md`, `site/catalog.json`, and `showcase.json` from the
canonical catalog sources (see
[`docs/public-catalog-facts.md`](../../docs/public-catalog-facts.md)).
Catalog changes are validated by review (see
[`CONTRIBUTING.md`](../../CONTRIBUTING.md)).

## `check-site`

`check-site` validated the retired October 2026 minimal homepage stage by
running `macos/aiup catalog --json`, checking removed duplicate media files in
`docs/media/` and old `docs/media/` links in `README.md`, and enforcing the
old single-`h1`, no-`<nav>`, no-`<section>`, autoplay-video homepage layout.

Do not run it. Current site rules, security headers (`site/_headers`), zero-JS
and zero-external-font boundaries, and review-only validation live in
[`site/README.md`](../../site/README.md). Refresh `site/catalog.json` via
`aiup catalog --sync-docs` (or [`scripts/sync-public-docs`](../sync-public-docs))
and review `site/` edits directly.
