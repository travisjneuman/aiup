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

Publish a native aiup v2 release after each change.

1. Run `scripts/bump-version NEW_VERSION` (`YYYY.MM.DD-NN`). It sets the
   `# aiup-runtime-version:` headers in `macos/catalog/manifest.tsv` and
   `catalog/platforms.tsv`. `build.rs` verifies that they agree and embeds the
   version in the binary at compile time.
2. Move the Unreleased entries in `CHANGELOG.md` under the new version.
3. Commit and push.
4. Run `scripts/release-v2 --publish` to build stripped multi-architecture
   binaries locally, sign `SHA256SUMS` with the local Ed25519 key, and publish
   the GitHub Release. The script can use a configured Windows build host.

## Showcase facts contract

This repo is listed on travisjneuman.com and github.com/travisjneuman.
`showcase.json` is the only source for public facts about this project
(schema: travisjneuman/travisjneuman `showcase/schema/showcase-v1.json`).

- If a change affects anything in it (counts, version, status, stack, links,
  summary), update `showcase.json` in the same commit. For Catalog tools
  (`key: tools`), run `aiup catalog --sync-docs` once from the checkout after
  source edits finish. It uses the curated entries in the canonical local
  export and refreshes the showcase metric, `docs/catalog.md`, and
  `site/catalog.json`. Do not hand-copy a count or substitute counts from
  installed tools, detected tools, Homebrew inventory, or recommendations. See
  `docs/public-catalog-facts.md`.
- Metric `source` strings are provenance, never executable instructions. Do not
  automatically run them. Measure other facts only with explicitly reviewed,
  authorized producers. Never infer a daemon count from a grep.
- Set a touched metric's `asOf` only when it was actually measured or its source
  evidence was reviewed. Set `updated` when facts change. A catalog refresh does
  not re-date platform/background claims or change status, summary, or links.
  The reviewed identity mappings are Catalog tools -> `tools`, macOS ->
  `platform`, and Daemons -> `background`. Adding the latter two keys preserves
  their historical evidence; it does not certify a fresh zero-daemon claim.
  The producer records optional public-safe input/export hashes on `tools`.
  Duplicate keys and ambiguous reviewed labels stop the write.
  `floor-2sig` metrics round down to two significant digits plus "+"
  (398 -> "390+").
- Never put private URLs, hostnames, user data, or private names in it.
- The profile repo's `scripts/showcase/sync-showcase.mjs` regenerates the GitHub
  cards, README table, and portfolio data from these files.
