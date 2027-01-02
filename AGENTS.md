# AGENTS.md | aiup

Instructions for any AI agent working in this repository. Follow the active global and workspace instructions first.

Docs map: [README.md](README.md) → [docs/README.md](docs/README.md) (front door for `docs/`).

## Public Copy Style (owner rule, 2026-10-05)

The owner keeps the canonical copy of this rule; keep this copy word-for-word in sync. Everything a visitor can read (site copy, README, docs pages, meta tags, titles, alt text, UI strings) must sound like Travis wrote it.

- **No em dashes (—)** anywhere public, and no spaced en dashes used as em dashes. Use a colon, a comma, parentheses, or a new sentence. Titles use ` | ` (for example `About | Site Name`).
- First person where a person is speaking, plain words, short sentences. Say what it does and what happened.
- Avoid AI tells: "not X but Y" / "rather than" setups, "built as a … surface", "demonstrates", "showcases", "leverage", "seamless", "robust", "passionate", "journey", slogans, and stacked triplets used for rhythm.
- No meta talk about the project's public positioning. If something is private, say so once, plainly.
- Only verified facts and numbers. Employers stay anonymized; named clients need Travis's OK.

## Release after every change (owner rule, 2026-10-14)

Publish a native aiup v2 release after each change:
1. Run `scripts/bump-version NEW_VERSION` (`YYYY.MM.DD-NN`) to update `# aiup-runtime-version:` in `macos/catalog/manifest.tsv` and `catalog/platforms.tsv` (`build.rs` verifies parity).
2. Move Unreleased entries in `CHANGELOG.md` under the new version.
3. Commit and push.
4. Run `scripts/release-v2 --publish` to build stripped multi-arch binaries locally, Ed25519-sign `SHA256SUMS`, and publish the GitHub Release.

## Showcase facts contract

`showcase.json` is the sole source for public facts on travisjneuman.com and github.com/travisjneuman (schema: `travisjneuman/travisjneuman` `showcase/schema/showcase-v1.json`).

- Update `showcase.json` in the same commit when counts, version, status, stack, links, or summary change. For Catalog tools (`key: tools`), run `aiup catalog --sync-docs` once after source edits finish to refresh `showcase.json`, `docs/catalog.md`, and `site/catalog.json` (`docs/public-catalog-facts.md`); never hand-copy or substitute detected/Homebrew counts.
- Metric `source` strings are inert provenance, never executable commands. Never infer daemon counts from grep. Set `asOf` only when measured/reviewed; `updated` when facts change; preserve `tools`, `platform`, `background` mappings (`floor-2sig` rounds down, e.g. 398 -> "390+").
- Never include private URLs, hostnames, user data, or private names. Profile sync runs via `travisjneuman/scripts/showcase/sync-showcase.mjs`.
