# Public catalog facts

## Population and joins

The `Catalog tools` metric (`key: tools`, exact string value in `showcase.json`) counts the top-level `tools` array exported from the local catalog checkout by `aiup catalog --json --platform all`. Those are the curated entries in `macos/catalog/manifest.tsv` (paired with `catalog/platforms.tsv`, `catalog/tool-meta.tsv`, and `catalog/categories.tsv`). It is not a count of tools installed on any machine.

Keep these populations separate:

- category tool counts describe curated entries in that category;
- Homebrew and package-manager extras describe local inventory outside the main catalog;
- detected-only software and manual-update apps are local inventory, not public curated catalog entries.

## Refresh command

After catalog source edits finish, run once from the repository root:

```bash
aiup catalog --sync-docs
```

This loads the local catalog files directly from the checkout, computes the canonical export, and makes no network requests, no local software scan, and no state-directory changes. Pass `--dry-run` to print which repository would be synced without writing files.

The command writes only these three generated outputs (and leaves unchanged files untouched):

- `site/catalog.json` includes `categories`, curated `tools`, `platformCounts`, and per-tool targets for macOS, Linux, and Windows. Homebrew categories have empty tool lists. The separate `recommended` array contains optional Homebrew packages.
- `docs/catalog.md` lists category tables, Linux and Windows preferred channels, platform totals, and a separate section for Homebrew categories and recommendations.
- `showcase.json`: updates only the `Catalog tools` metric (`key: tools`, exact value, `asOf` UTC date, and `provenance` containing `population`, `runtimeVersion`, `manifestSha256`, and `exportSha256`) and the top-level `updated` date.

Status, summary, links, and the reviewed `platform` (`macOS`) and `background` (`Daemons`) metrics in `showcase.json` stay untouched. Metric `source` strings are descriptive provenance and are never executed.

`README.md`, `site/index.html`, and `site/llms.txt` do not hardcode catalog counts or release versions, so they do not drift when catalog entries change.

Include the refreshed outputs in the same commit as the catalog source change. Do not copy counts by hand or run a second export just to test idempotence.

## Media boundary

`aiup catalog --sync-docs` writes text and JSON files only. It never generates, resizes, or copies media or social-card images. Brand and social-card updates remain separate tasks; see [`site/brand/README.md`](../site/brand/README.md) and [`docs/media/README.md`](media/README.md).

## Failure and review contract

`aiup catalog --sync-docs` stops with an actionable error before replacing outputs if required source files are missing, output paths are symlinks or non-regular files, or `showcase.json` has duplicate metric keys or ambiguous reviewed labels (`Catalog tools`, `macOS`, `Daemons`).

All intended outputs are computed in memory first, staged beside their destinations, and atomically renamed into place. A staging failure leaves existing public outputs unchanged.

Review the source and output diff. The project validates changes by review, with no CI workflow or scheduled cloud refresh.
