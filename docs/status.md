# Scope, completion, and next work

For the current published release version and history, see [CHANGELOG.md](../CHANGELOG.md) and [GitHub Releases](https://github.com/travisjneuman/aiup/releases). For current catalog totals, see [docs/catalog.md](catalog.md) and [`site/catalog.json`](../site/catalog.json).

## Current product scope

aiup ships as a single native Rust binary across macOS, Linux, and Windows. The binary embeds the catalog, its platform install targets, and the Ratatui + `nucleo-matcher` terminal catalog. `aiup self-update` verifies Ed25519-signed release checksums before replacing the binary. See the [changelog](../CHANGELOG.md) and [install instructions](../README.md#-one-minute).

Run `aiup check` to see pending updates or `aiup list` to browse the catalog. A plain `aiup` run applies supported system and installed-tool updates. Use `aiup only TOOL` to install or update one tool. The macOS support baseline is 14+ (Apple silicon and Intel); Linux builds target ARM64 and x86-64 (glibc 2.31+); Windows builds target x64.

The [TUI performance foundation](tui-performance-foundation-2026-08-26.md), [second performance review](tui-performance-slice-2-2026-08-26.md), [Updates category review](dynamic-updates-category-2026-08-27.md), and [regression closure](tui-performance-regression-closure-2026-08-27.md) record work on the earlier macOS picker.

## Several computers

`aiup fleet` shows each computer's progress and logs in a live dashboard (or line-by-line with `--plain`). Fleet streams NDJSON events over SSH. A detached remote run continues if SSH drops, and the dashboard reconnects to pick up the stream. Fleet runs Tailscale updates last. See the [fleet guide](fleet.md).

## Linux and Windows

Linux and Windows builds run the same Rust codebase and catalog as macOS. `catalog/platforms.tsv` supplies platform-specific install targets. The [cross-platform design](cross-platform-design.md) records the earlier Python rollout.

Plain runs start with available system upgrades, including Windows Update when elevated. They then handle catalog tools and package lanes, including firmware on Linux. Run `aiup system [--yes]` for just the system update lane. System updates default to `auto` on all three platforms. Recipes default to on and each new or changed recipe requires terminal approval.

## Current limitations

- System updates depend on the package managers and privileges available on each computer.
- Downloading releases or checking remote versions needs network access. The installed catalog opens offline.
- There is no repository CI workflow. Builds and releases run locally.
- Catalog and provider maintenance is ongoing as upstream tools, installers, OS floors, and trust requirements change.
- Product media in `site/media/` reflects the October 2026 macOS terminal capture from before the Rust v2 cutover.

## Site and publication status

The static site at [aiup.neuman.dev](https://aiup.neuman.dev/) is dependency-free HTML and CSS with zero JavaScript. It presents the aiup lockup, overview copy, macOS/Linux/Windows install commands, everyday commands, privacy and cleanup boundaries, an on-demand 32-second overview video (no forced autoplay), a static catalog preview with an opt-in `<details>` disclosure for the animated GIF (with a `prefers-reduced-motion: reduce` poster fallback), and links to GitHub, docs, and `/catalog.json`. It hardcodes no release version or tool count.

Metadata, WebSite/SoftwareApplication/Person JSON-LD, the favicon and manifest suite, `robots.txt`, `sitemap.xml`, `llms.txt`, static 404 behavior, and security headers (`site/_headers`) back the page. The site uses system fonts and self-hosted assets only, with no external font, remote runtime asset, analytics, cookie, tracker, or service worker.

`aiup catalog --sync-docs` updates `docs/catalog.md`, `site/catalog.json`, and the `Catalog tools` metric in `showcase.json` from the local catalog. Media shared by the public site and the GitHub README lives in `site/media/`. See [public catalog facts](public-catalog-facts.md).

Publication uses the existing GitHub-connected Cloudflare Pages path; direct Wrangler publication is not part of the project workflow. Source, GitHub, provider-linked check, public HTTP, browser/device, assistive-technology, social-preview, and owner evidence remain distinct claims.

## Media and brand status

The GIF and screenshots in `site/media/` show the macOS picker as it looked on 2026-10-14, captured in macOS Terminal at 100 x 30 cells against the public capture fixture (`1020 x 618`). Hashes, timing, and the capture method are recorded in [`media/README.md`](media/README.md) and [`media/capture-manifest.json`](media/capture-manifest.json). The earlier rendered set (`2016 x 1208`) is kept in [`media/archive/`](media/archive/capture-manifest-2026-08-26.json).

The homepage video at `site/media/aiup-brag.mp4` (32 seconds, dated 2026-10-14) plays only when a visitor starts it with the native browser controls; it does not autoplay on load. The looping GIF is placed inside an opt-in `<details>` toggle with a reduced-motion poster fallback so visitors are not exposed to uncontrolled motion.

The brand suite retains the open terminal, chevron, underscore, and cyan/mint/purple identity, including scalable sources, favicon/PWA/maskable derivatives, and the 1200 x 630 Open Graph and 1280 x 640 GitHub social cards. The archived original remains byte-identical. See [`../site/brand/README.md`](../site/brand/README.md).

## Repository and community status

The repository is public on `main`. Its homepage is `https://aiup.neuman.dev`. Native downloads ship through [GitHub Releases](https://github.com/travisjneuman/aiup/releases).

Public bug reports and catalog requests use GitHub Issues with structured forms. Pull requests have a checklist. Contribution, support, and security policies are published at the repository root.

Cleanup stays narrowly scoped: `aiup cleanup homebrew` is bulk preview only, applying cleanup is single `bc:<name> --apply` only, and aiup never passes `--zap` or deletes files in `~/Library`. [Issue #1](https://github.com/travisjneuman/aiup/issues/1) records the earlier cleanup-boundary correction.

Catalog breadth is lower priority than trustworthy lifecycle behavior for existing entries.

## Workstream disposition

The [August performance and regression review](tui-performance-regression-closure-2026-08-27.md) covers the earlier macOS implementation. Ongoing work includes refreshing product media for the native Rust TUI and live browser/device checks after site deployment.
