# aiup public site

Up: [README](../README.md) · [docs](../docs/README.md). See [media provenance](../docs/media/README.md) and [logo and icon sources](brand/README.md).

Static files for **https://aiup.neuman.dev**. Cloudflare Pages serves this
directory through the repository's existing GitHub-connected publication path.
Do not publish it directly with Wrangler.

## Architecture and content ownership

The homepage is intentionally minimal and points to GitHub:

- `index.html` presents the aiup lockup with the continuously looping TUI
  animation small beneath it (and its reduced-motion poster), a short video
  about aiup in the main column (it plays on load, muted, with controls, and
  does not loop), and one GitHub repository link in the footer with the aiup
  mark on the left and a GitHub icon on the right. The page shows no tool
  count;
- `styles.css` owns the dependency-free responsive stage without recreating a
  terminal frame around media that already contains sanitized Terminal chrome;
- `catalog.json` contains the machine-readable aiup catalog, including Linux and
  Windows install targets.
- `media/` is the single source for the product media used by the site and the
  GitHub README.
- `brand/` contains the accepted canonical and derived brand suite;
- `robots.txt`, `sitemap.xml`, `llms.txt`, `manifest.webmanifest`, `_headers`,
  `_redirects`, metadata, and JSON-LD preserve nonintrusive discovery,
  security, and routing behavior;
- `404.html` provides the static noindex recovery page.

The repository README covers installation and how aiup works. The native
`aiup catalog --sync-docs` command refreshes `docs/catalog.md`,
`site/catalog.json`, and the Catalog tools metric in `showcase.json` from the
local catalog source.
See [public catalog facts](../docs/public-catalog-facts.md).

The page has no JavaScript. The GIF, reduced-motion picture source, video, and
GitHub destination therefore remain useful without a runtime behavior layer.
The video uses the `autoplay muted playsinline` attributes and `_headers` allows
`autoplay=(self)`. Without a script, reduced-motion visitors still get the
muted autoplay; the native controls let them pause it.
The animation includes an infinite-loop NETSCAPE extension and repeats its six-state
narrative continuously. It lasts longer than five seconds and has no playback
control, so the page has a known WCAG 2.2.2 limitation and does not claim
complete WCAG conformance.

## Refresh public facts

From the repository root, after catalog source edits finish:

```bash
aiup catalog --sync-docs
```

Include the generated files in the same commit as the source change.

## Validation

The project validates changes by review. Please describe what you reviewed in your pull request.

The legacy `scripts/check-site` uses Python's standard library. Its media
checks were written for the old mirror between `docs/media/` and `site/media/`.

For a bounded local preview, serve this existing directory from the canonical
checkout and open it in a local browser preview. Stop the server afterward. Do
not install or run a separate browser payload.

## Publication

Completed site work is pushed to `main`, and the existing Cloudflare Pages
integration publishes `site/`. I accept site changes after I review them. No
direct Cloudflare publication, new resource, analytics, tracker, cookie,
external font, remote runtime asset, or service worker is part of this site.

The homepage media are `media/aiup-brag.mp4` (with `media/aiup-brag-poster.jpg`)
in the main column and `media/aiup-list.gif` under the lockup; the GIF's static
poster is used only for reduced motion. Capture and brand provenance
live in [`docs/media/README.md`](../docs/media/README.md) and
[`brand/README.md`](brand/README.md).
