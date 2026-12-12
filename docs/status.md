# Scope, completion, and next work

Status date: **2026-12-12**

Current version: **2026.12.12-01**

## Current product scope

Release `2026.12.12-01` moved aiup to a single native Rust binary on macOS, Linux, and Windows. The binary includes the catalog, its platform install targets, and the interactive list. `aiup self-update` verifies Ed25519-signed release checksums before replacing the binary. See the [changelog](../CHANGELOG.md#20261212-01) and [install instructions](../README.md#-one-minute).

Run `aiup check` to see pending updates or `aiup list` to browse the catalog. A plain run applies supported system and installed-tool updates. Use `aiup only TOOL` to install or update one tool. The macOS support baseline is 14+.

The [TUI performance foundation](tui-performance-foundation-2026-08-26.md), [second performance review](tui-performance-slice-2-2026-08-26.md), [Updates category review](dynamic-updates-category-2026-08-27.md), and [regression closure](tui-performance-regression-closure-2026-08-27.md) record work on the original macOS picker.

## Several computers

`aiup fleet` shows each computer's progress and logs in a live dashboard. Fleet v2 streams NDJSON events over SSH. A detached remote run continues if SSH drops, and the dashboard reconnects to pick up the stream. Fleet runs Tailscale updates at the end. See the [fleet guide](fleet.md).

## Linux and Windows

The Linux and Windows builds use the same Rust code and catalog as macOS. `catalog/platforms.tsv` supplies platform-specific install targets. The [cross-platform design](cross-platform-design.md) records the earlier Python rollout.

Plain runs start with available system upgrades, including Windows Update when elevated. They then handle catalog tools and package lanes, including firmware on Linux. Run `aiup system [--yes]` for just the system managers. System updates default to `auto` on all three platforms. Recipes default to on and each recipe still needs terminal approval.

## Current limitations

- System updates depend on the package managers and privileges available on each computer.
- Downloading the release needs GitHub access. The installed catalog opens offline.
- There is no repository CI workflow. Current validation is local.
- Catalog/provider maintenance is ongoing as upstream tools, installers, macOS floors, and trust requirements change.
- The August 2026 site review covered the minimal site and the original 2016×1208 media. The local 1280×800 desktop preview showed no overflow, visible keyboard focus, and the reduced-motion poster when the picture branch was forced. A 41-second recording showed more than three GIF loops. The 375px viewport resize timed out. I accepted the August set on 2026-08-26 and the recaptured GIF and screenshots on 2026-10-14. The October recapture is still pending browser review.

## Site and publication status

The static site at [aiup.neuman.dev](https://aiup.neuman.dev/) is deliberately minimal and GitHub-first. Its visible homepage contains the aiup lockup, the real continuously looping TUI GIF (small, under the lockup) with a poster only for reduced motion, the website video in the main column, and one repository link in the footer (aiup mark, `travisjneuman/aiup`, and a GitHub icon in the brand gradient). It shows no tool count. The GIF has no playback control; the video has the browser's own controls. The page has no JavaScript. The GitHub README owns installation, explanation, catalog, lifecycle, and safety content. The expanded marketing site and screenshot reel introduced at `677e1ed2aa245c1bffdcd5835b91ba1b73d58883` remain retired.

Metadata, WebSite/SoftwareApplication/Person JSON-LD, the favicon and manifest suite, robots, sitemap, `llms.txt`, static 404 behavior, and security headers remain behind the restrained page. The site has no framework, external runtime asset, external font, analytics, cookie, tracker, or service worker. Since 2026-10-14 both social cards come from `scripts/build-social-cards`: the lockup and the line "Your tool stack. One list." next to the real collapsed list screenshot. They carry no tool count, so the social alt text carries none either. The earlier SVG cards, which showed 131 entries in their source and 81 in their rendered PNGs, are kept in `site/brand/source/archive/`.

`aiup catalog --sync-docs` updates the public catalog files and the Catalog tools metric from the local catalog. Media used by the public site and the GitHub README lives in `site/media/`. See [public catalog facts](public-catalog-facts.md).

Publication remains the established GitHub-connected Cloudflare Pages path; direct Wrangler publication is not part of the project workflow. Source, GitHub, provider-linked check, public HTTP, browser/device, assistive-technology, social-preview, and owner evidence remain distinct claims.

## Media and brand status

The GIF and screenshots show the macOS picker as it looked on 2026-10-14. I ran `aiup list` in a macOS Terminal window at 100 × 30 cells against the public capture fixture, sent the keys to that window, and saved each state with `screencapture`. Nothing was drawn or edited afterwards, and the fixture's `brew` rejects every change, so nothing was installed or adopted. Each image is 1020 × 618. The six-frame, 10.78-second GIF covers the overview, the Gemini search, the expanded Homebrew list, Raycast's switch context, the cancelled `[y/N]` prompt and the overview again, and it repeats (`loop=0`). Hashes, timing and the method are in [`media/README.md`](media/README.md) and [`media/capture-manifest.json`](media/capture-manifest.json). The earlier rendered set from source `c15f3366dc96d3b8440e2359ef46d64ec229e87b` (2016 × 1208) is kept in [`media/archive/`](media/archive/capture-manifest-2026-08-26.json) and git history.

The owner-directed absence of a playback control means the animation's greater-than-five-second autoplay is a known WCAG 2.2.2 limitation. Reduced-motion users receive the static poster through the native `<picture>` media query; the site does not claim complete WCAG conformance.

The 2026-10-14 recapture keeps the same six states as the 2026-08-26 set, and I accepted it on 2026-10-14. An earlier muted capture was rejected because an inherited `NO_COLOR=1` flattened the indexed palette.

The brand suite retains the open terminal, chevron, underscore, and cyan/mint/purple identity. It includes scalable sources, favicon/PWA/maskable derivatives, and the 1200 × 630 Open Graph and 1280 × 640 GitHub social cards made from the real screenshot. The archived original remains byte-identical. See [`../site/brand/README.md`](../site/brand/README.md).

The homepage has a [32-second video](../site/media/aiup-brag.mp4) dated 2026-10-14 at `site/media/aiup-brag.mp4`. It shows a Terminal window drawn from my 2026-10-06 update report and uses the October screenshots to show `aiup list`. It plays once on load with the sound muted. Visitors can pause it with the player controls. A browser check of the video on the live site is still open. See the [media notes](media/README.md).

## Repository and community status

The repository is public on `main`. Its homepage is `https://aiup.neuman.dev`. Native downloads are distributed through [GitHub Releases](https://github.com/travisjneuman/aiup/releases).

Public bug reports and requests go through Issues. Bug reports and catalog/tool requests have structured forms. Pull requests have a checklist. Contribution, support, and security policies are published at the repository root. The repository contains the accepted 1280 × 640 GitHub social-preview asset. The GitHub preview setting and its deployed rendering still need review.

The generated Homebrew `recommended` blurb now states aiup's narrow guarantee: aiup does not pass `--zap` or directly delete `~/Library`, while Homebrew and vendor behavior may vary. [Issue #1](https://github.com/travisjneuman/aiup/issues/1) records the correction.

Catalog breadth is lower priority than trustworthy lifecycle behavior for existing entries.

## Workstream disposition

The [August performance and regression review](tui-performance-regression-closure-2026-08-27.md) covers the original macOS implementation. Open site work includes mobile and Safari rendering, reduced-motion and assistive-technology review, the deployed social preview, and the GIF playback limitation.
