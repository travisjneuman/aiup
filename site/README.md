# aiup public site

Up: [README](../README.md) · [docs](../docs/README.md). See [media provenance](../docs/media/README.md) and [logo and icon sources](brand/README.md).

Static files for **https://aiup.neuman.dev**. Cloudflare Pages serves this directory through the repository's existing GitHub-connected publication path. Do not publish it directly with Wrangler.

## Architecture and content ownership

- `index.html` presents the aiup lockup, real overview text, macOS/Linux/Windows install commands, everyday commands, privacy and cleanup boundaries, an on-demand 32-second overview video (no forced autoplay), a static catalog preview with an opt-in `<details>` toggle for the animated GIF (with a reduced-motion poster fallback), and links to GitHub, docs, and `/catalog.json`. The page hardcodes no release version or tool count.
- `styles.css` provides the dependency-free responsive layout using system fonts and the existing brand palette (`#0b0c23` navy, `#eef0ff` mist, `#4de0ff` cyan, `#4ef0c4` mint, `#c084fc` purple). It avoids viewport height clipping (`overflow-y: hidden`) so keyboard navigation and 200% to 400% browser zoom stay readable and scrollable.
- `catalog.json` holds the machine-readable aiup catalog with macOS, Linux, and Windows targets.
- `media/` holds the product media shared by the site and the GitHub README.
- `brand/` holds the accepted canonical and derived brand assets.
- `robots.txt`, `sitemap.xml`, `llms.txt`, `manifest.webmanifest`, `_headers`, `_redirects`, metadata, and JSON-LD handle discovery, security headers, and routing.
- `404.html` provides the static `noindex` recovery page.

The native `aiup catalog --sync-docs` command refreshes `docs/catalog.md`, `site/catalog.json`, and the `Catalog tools` metric in `showcase.json` from the local catalog source. See [public catalog facts](../docs/public-catalog-facts.md).

The site uses zero JavaScript, zero external fonts, and zero remote runtime assets, matching the strict `Content-Security-Policy` in `_headers` (`script-src 'self'; style-src 'self'`). The overview video uses native browser controls without `autoplay`. The catalog preview displays a static screenshot by default and places the looping GIF inside an opt-in `<details>` disclosure with a `prefers-reduced-motion: reduce` poster fallback.

## Refresh public facts

From the repository root, after catalog source edits finish:

```bash
aiup catalog --sync-docs
```

Include the generated files in the same commit as the source change.

## Review and publication

The project validates changes by review. Describe what you reviewed in your pull request.

Completed site work is pushed to `main`, and the existing Cloudflare Pages integration publishes `site/`. No direct Cloudflare publication, new resource, analytics, tracker, cookie, external font, remote runtime asset, or service worker is part of this site.

Capture and brand provenance live in [`docs/media/README.md`](../docs/media/README.md) and [`brand/README.md`](brand/README.md).
