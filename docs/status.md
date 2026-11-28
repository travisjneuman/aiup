# Scope, completion, and next work

Status date: **2026-11-28**

Current version: **2026.11.28-03**

## Current product scope

aiup is a local-first Bash TUI for macOS. A Python version for Linux and Windows is new, and so far it has run on Arch Linux, Windows 11 and Windows Server 2022 (see [Linux and Windows](#linux-and-windows)). On macOS the current implementation can:

- scan installed managed tools and update only what is present;
- list Apple software updates with `aiup check` and `aiup plan`, install eligible updates in a plain run, and leave major macOS upgrades for System Settings;
- update App Store apps by default when `mas` is installed and signed in, and report when a macOS update needs a reboot;
- require and maintain fzf as interactive infrastructure;
- install, update, remove, or adopt catalog items through explicit actions;
- browse the managed catalog, detected-only local software, and Homebrew inventory through focused views;
- show the installed version immediately from the session snapshot and append an available version only after cached or lazy provider metadata confirms a newer release;
- read each tool's newest release from the source it actually installs from: Homebrew's metadata (refreshed when older than the 15-minute cache window) for Homebrew packages, and the vendor's own release channel, the npm registry or PyPI for everything else, fetched concurrently in one pass;
- show a dynamic Updates category first, with truthful checking, verified-current, verified-newer, and unavailable-to-verify states;
- update one verified item, selected verified items, or an explicitly confirmed dependency-ordered snapshot of all bulk-eligible verified items through the existing authoritative updater;
- validate once per interactive entry, materialize a coherent state snapshot, and serve cursor/search/resize/category helpers from an exact-runtime private session;
- reuse only versioned, fingerprinted, atomically published disposable cache generations while treating live state as authoritative for every mutation;
- group the catalog entries into named categories, each heading with an installed bar and `N of T installed`, and mark every row's state with `●`, `◐`, `○`, `◇` or `◆`;
- search inside collapsed categories, match category names, label each hit with its category, and restore a clean picker after provider actions;
- keep query typing, category toggles, navigation, resize, and documentation return on materialized session data with exact fzf row identity tracking;
- coalesce and negatively cache bounded remote metadata reads, then prefetch installed managed items only with two read-only workers after the picker becomes interactive;
- avoid passing `--zap` or directly deleting `~/Library` when an existing app is handed to Homebrew, without claiming universal vendor behavior;
- check official desktop-app metadata before downloading a replacement and validate the replacement before activation;
- report self-updating Homebrew apps that are already at or past Homebrew's version as `current (self-updated)` and skip the Homebrew download, never installing an older build over a newer one;
- defer, never replace, an app bundle that is running, and retry deferred tools through `aiup resume`/`aiup retry`;
- defer, never upgrade blindly, an app cask whose Homebrew metadata cannot be read during a run, and let `aiup resume` ask again about a declined or deferred switch to Homebrew;
- stop the running command on Ctrl-C, print the results, and let `aiup resume` rerun the interrupted and unreached tools using each tool's newest saved result;
- report a version that went down as `downgraded`;
- download the run's outdated Homebrew formulae and casks in one parallel `brew fetch` before upgrading them one at a time, leaving out open and self-updated apps;
- clear Homebrew, npm and uv download caches after an update run unless another process is using them, delete previous tool versions that installers keep, and prune pnpm's package store once a day (`AIUP_CLEANUP_CACHES=0` keeps them);
- update plain npm tools and uv tools in two background lanes while Homebrew upgrades run (`AIUP_PARALLEL=0` turns this off);
- ask before installing an npm release that lost the provenance record its installed version had, allow only the install scripts each npm tool needs, and turn on Homebrew bottle attestations when `gh` is signed in;
- show release notes for each available update in `aiup check` and `aiup plan`, cached per version;
- print results as JSON with `--json`, use exit status 0, 1, 2 and 130, and answer a mistyped command with one line;
- check for updates and show a macOS notification with `aiup notify`, for a schedule the user sets up;
- move a setup to another Mac with `aiup export` and `aiup import`;
- page `aiup logs` output through `less` in a terminal;
- run vendor install scripts only after an HTTPS-only download to a private file succeeds and is non-empty;
- name a tool's settings and session data before `aiup remove` takes it, and move that data to Trash;
- carry only maintained catalog entries, installing each from the official channel that publishes first;
- let one setting (`aiup channel --policy newest|keep|brew`) choose the install channel for every tool without a per-tool pick, and note in the check and update reports when another channel has a newer release;
- keep generated catalog documentation synchronized with the manifest;
- install publicly without probing a maintainer checkout or personal path;
- run the latest published release: check a one-line release pointer on each run, download the runtime and catalog pinned to that release's commit only when it changes, and validate the pair before atomically activating one generation;
- run the last validated release when the pointer is unreachable or a new download is empty, invalid, mismatched, or partial, so public installs work offline; and
- keep local-checkout execution behind an explicit non-empty `AIUP_SOURCE_PATH` opt-in.

The cache/session authority and first performance slice are documented in [TUI performance foundation](tui-performance-foundation-2026-08-26.md). The lazy/eager/background boundaries, provider TTLs, invalidation rules, fallbacks, and second-slice measurements are documented in [TUI performance slice 2](tui-performance-slice-2-2026-08-26.md). The virtual-category identity, verified bulk-update boundary, and invalidation behavior are documented in [Dynamic Updates category and safe bulk updating](dynamic-updates-category-2026-08-27.md). The independently reproduced contract, fault, security, performance, command, PTY, and publication evidence is in [TUI performance and regression closure](tui-performance-regression-closure-2026-08-27.md).

The public support baseline is macOS 14+ with Bash 3+, Python 3, and curl. Individual products can impose stricter constraints recorded in the [dated 83-entry accuracy audit](catalog-accuracy-2026-08-25.md). That audit left 81 managed entries with executable contracts.

## Several computers

`aiup fleet` (2026.11.10-01) runs plain `aiup` on this computer and on every computer in a local list at the same time, over SSH. Each computer follows its own settings for system updates, installed tools and packages. Remote runs use `sudo -n` when they need sudo. Fleet marks computers that report a reboot is needed. Optional Tailscale discovery finds tailnet computers that answer `aiup version`. See [fleet.md](fleet.md).

## Linux and Windows

New. So far it has run on Arch Linux, Windows 11 and Windows Server 2022; other distros and versions are untried. aiup on Linux and Windows is a Python 3.9+ program in `runtime/aiup/` with no third-party packages. It reads the same catalog as macOS, plus `catalog/platforms.tsv` for each tool's Linux and Windows install targets. A small launcher runs the published release named by the same `macos/release` pointer, checks every file against `runtime/FILES`, and runs the last validated release when offline. Install guides: [Linux](../linux/README.md) and [Windows](../windows/README.md). Design: [cross-platform design](cross-platform-design.md). Since 2026.11.28-01, a plain run also covers packages from npm, pnpm, bun, uv, pipx, cargo, go, gem, rustup, mise and editor extensions, each lane set with `aiup settings extras`, and optional [recipes](recipes.md) cover tools outside the catalog on every system.

Plain runs start with available system upgrades, including Windows Update when elevated. They then handle catalog tools and package lanes, including firmware on Linux. Run `aiup system [--yes]` for just the system managers. System updates default to `auto` on all three platforms. Recipes default to on and each recipe still needs terminal approval.

## Current limitations

- aiup on Linux and Windows is new, and so far it has run on Arch Linux, Windows 11 and Windows Server 2022. Every command in `aiup help` runs there. Two macOS commands don't: `aiup cleanup` (only `aiup cleanup history` works; `aiup remove TOOL` moves a tool's known user data to the Trash or Recycle Bin instead) and `aiup catalog --contracts`. Each prints `<command> is macOS only.` and exits 1. `aiup settings cleanup` is stored so exports stay portable, and has no effect there.
- There is no packaged installer. Releases are published by updating the `macos/release` pointer; there are no Git tags.
- A first public run needs GitHub access; later runs fall back to the last validated release when offline.
- There is no repository CI workflow. Current validation is local.
- Catalog/provider maintenance is ongoing as upstream tools, installers, macOS floors, and trust requirements change.
- The minimal site contract and asset bytes pass local static validation. A local browser preview rendered a clean 1280×800 desktop screenshot, reported no page overflow at its comparable 1683×1052 CSS viewport, exposed only the skip and GitHub links in keyboard order with visible focus, and loaded the 2016×1208 poster when the native `<picture>` branch was forced applicable. A 41-second recording of the current GIF covered more than three complete cycles without adding a control to the accessibility tree. The preview's 375px viewport resize timed out and did not apply, so a true mobile render remains unverified. These checks do not replace Safari/physical-device, screen-reader/assistive-technology, or social-preview acceptance. I accepted the 2026-08-26 six-state media and minimal site design. These preview checks used that earlier 2016×1208 set; the 2026-10-14 recapture has not had a browser preview yet. I accepted the 2026-10-14 GIF and screenshots on 2026-10-14.

## Site and publication status

The static site at [aiup.neuman.dev](https://aiup.neuman.dev/) is deliberately minimal and GitHub-first. Its visible homepage contains the aiup lockup, the real continuously looping TUI GIF (small, under the lockup) with a poster only for reduced motion, the website video in the main column, and one repository link in the footer (aiup mark, `travisjneuman/aiup`, and a GitHub icon in the brand gradient). It shows no tool count. The GIF has no playback control; the video has the browser's own controls. The page has no JavaScript. The GitHub README owns installation, explanation, catalog, lifecycle, and safety content. The expanded marketing site and screenshot reel introduced at `677e1ed2aa245c1bffdcd5835b91ba1b73d58883` remain retired.

Metadata, WebSite/SoftwareApplication/Person JSON-LD, the favicon and manifest suite, robots, sitemap, `llms.txt`, static 404 behavior, and security headers remain behind the restrained page. The site has no framework, external runtime asset, external font, analytics, cookie, tracker, or service worker. Since 2026-10-14 both social cards come from `scripts/build-social-cards`: the lockup and the line "Your tool stack. One list." next to the real collapsed list screenshot. They carry no tool count, so the social alt text carries none either. The earlier SVG cards, which showed 131 entries in their source and 81 in their rendered PNGs, are kept in `site/brand/source/archive/`.

`scripts/check-site` validates the minimal visible contract, sole GitHub destination, GIF/poster picture, absence of playback controls and external JavaScript, lack of secondary TUI stills and retired sections, exact semantic sequence/timing/playback manifest, metadata and JSON-LD, cache versions, local references, image dimensions, generated catalog data, canonical media mirrors, support files, headers, and public-safety boundaries. `scripts/sync-public-docs` owns the README catalog block, generated catalog documents, catalog JSON, Catalog tools showcase metric, and site text metadata. It uses one local `macos/aiup` definition export for every count, plus one local runtime catalog export that adds each tool's Linux and Windows install targets, and preserves unrelated metric claims/dates. The default also copies the one-way media mirror; `--skip-media` refreshes text only. It does not inject a catalog table or regenerate media. See [public catalog facts](public-catalog-facts.md).

Publication remains the established GitHub-connected Cloudflare Pages path; direct Wrangler publication is not part of the project workflow. Source, GitHub, provider-linked check, public HTTP, browser/device, assistive-technology, social-preview, and owner evidence remain distinct claims.

## Media and brand status

The GIF and screenshots were captured again on 2026-10-14, so they show the current list layout (category names, installed bars, state marks and the framed picker). I ran the real `aiup list` in a macOS Terminal window at 100 × 30 cells against the public capture fixture, sent the keys to that window, and saved each state with `screencapture`. Nothing was drawn or edited afterwards, and the fixture's `brew` rejects every change, so nothing was installed or adopted. Each image is 1020 × 618. The six-frame, 10.78-second GIF covers the overview, the Gemini search, the expanded Homebrew list, Raycast's switch context, the cancelled `[y/N]` prompt and the overview again, and it repeats (`loop=0`). Hashes, timing and the method are in [`media/README.md`](media/README.md) and [`media/capture-manifest.json`](media/capture-manifest.json). The earlier rendered set from source `c15f3366dc96d3b8440e2359ef46d64ec229e87b` (2016 × 1208) is kept in [`media/archive/`](media/archive/capture-manifest-2026-08-26.json) and git history.

The owner-directed absence of a playback control means the animation's greater-than-five-second autoplay is a known WCAG 2.2.2 limitation. Reduced-motion users receive the static poster through the native `<picture>` media query; the site does not claim complete WCAG conformance.

The 2026-10-14 recapture keeps the same six states as the 2026-08-26 set, and I accepted it on 2026-10-14. An earlier muted capture was rejected because an inherited `NO_COLOR=1` flattened the indexed palette.

The brand suite retains the open terminal, chevron, underscore, and cyan/mint/purple identity. It includes scalable sources, favicon/PWA/maskable derivatives, and the 1200 × 630 Open Graph and 1280 × 640 GitHub social cards made from the real screenshot. The archived original remains byte-identical. See [`../site/brand/README.md`](../site/brand/README.md).

The homepage has a 32 second video about aiup (`docs/media/aiup-brag.mp4`, 2026-10-14), made by `scripts/brag/film.py` with its own synthesized music. It shows that plain `aiup` updates everything it finds, with a Terminal window drawn from the real report of my 2026-10-06 update run, and that `aiup list` opens the catalog, using the real screenshots. It plays on load, muted, with controls, and does not loop; `_headers` allows `autoplay=(self)` for it. The video was made before the current catalog, and it will be re-rendered to match it. Visitors who ask for reduced motion still get the autoplay, since the page has no script to stop it; they can pause it with the controls. A browser check of the video on the live site is still open. See [`media/README.md`](media/README.md).

## Repository and community status

The repository is public on `main`. Its current About description is “Local-first macOS TUI to scan, update, install, remove, and browse reviewed AI and developer tools.” Its homepage is `https://aiup.neuman.dev`. The current topics are `ai`, `ai-tools`, `bash`, `catalog`, `cli`, `developer-tools`, `fzf`, `homebrew`, `llm`, `local-first`, `macos`, `package-manager`, `terminal`, `tool-manager`, and `tui`.

Public bug reports and requests go through Issues. Bug reports and catalog/tool requests have structured forms; pull requests have a scoped checklist. Contribution, support, and security policies are published at the repository root. The empty Wiki and Projects tabs are disabled, Discussions remain disabled, and there is no tag, GitHub release, or Actions workflow. The repository contains the accepted 1280 × 640 GitHub social-preview asset; confirmation of the account-bound GitHub social-preview setting and its deployed rendering remains a separate manual acceptance lane.

The generated Homebrew `recommended` blurb now states aiup's narrow guarantee: aiup does not pass `--zap` or directly delete `~/Library`, while Homebrew and vendor behavior may vary. [Issue #1](https://github.com/travisjneuman/aiup/issues/1) records the correction.

Future tagged-release, CI, and cross-platform decisions remain separate scopes. Catalog breadth is lower priority than trustworthy lifecycle behavior for existing entries.

## Workstream disposition

The current macOS tool, dynamic Updates category and safe bulk-update slice, public repository, minimal site, continuously looping media, brand/discovery suite, and public documentation are complete for their dated scope. The independent final performance/regression closure passed all its public source, runtime, test, performance, PTY, publication, and readback gates. True 375px/mobile and Safari/physical-device rendering, actual OS reduced-motion, screen-reader/assistive-technology review, deployed social-preview acceptance, and reconsideration of the acknowledged WCAG 2.2.2 motion limitation remain separate optional release-hardening work. The automated PTY runs do not cover them.
