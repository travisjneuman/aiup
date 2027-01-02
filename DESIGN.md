# aiup Design System

Up: [README](README.md) · [ARCHITECTURE](ARCHITECTURE.md) · [site/README](site/README.md).

aiup has two visual surfaces: the terminal UI (Ratatui + plain CLI output) and the static website (`site/`, published at `aiup.neuman.dev`). Both share the same dark navy palette, crisp contrast, and plain-spoken copy style.

## Website palette and tokens (`site/styles.css`)

| Token | Value | Role |
| --- | --- | --- |
| `--navy` | `#0b0c23` | Page background |
| `--code-bg` | `#08091a` | Code blocks, command pills, and shell tags |
| `--surface` | `#121436` | Card and panel surfaces |
| `--surface-strong` | `#171a44` | Hover surfaces and elevated controls |
| `--border` | `rgba(154, 160, 212, 0.26)` | Default hairline borders |
| `--border-strong` | `rgba(77, 224, 255, 0.48)` | Focused and highlighted edges |
| `--mist` | `#eef0ff` | Primary body text |
| `--muted` | `#b8bde8` | Secondary copy, captions, and metadata |
| `--cyan` | `#4de0ff` | Primary links, focus outlines, and command accents |
| `--mint` | `#4ef0c4` | Hover accents and positive status |
| `--purple` | `#c084fc` | Subtle ambient glow and brand gradient start |

### Verified contrast ratios (WCAG 2.1 AAA)

| Foreground | Background | Ratio |
| --- | --- | --- |
| `--mist` (`#eef0ff`) | `--navy` (`#0b0c23`) | `17.0:1` |
| `--muted` (`#b8bde8`) | `--surface` (`#121436`) | `9.7:1` |
| `--cyan` (`#4de0ff`) | `--code-bg` (`#08091a`) | `12.8:1` |
| `--cyan` (`#4de0ff`) | `--surface` (`#121436`) | `11.4:1` |
| `--mint` (`#4ef0c4`) | `--surface` (`#121436`) | `12.4:1` |
| `#070818` | `--cyan` (`#4de0ff`) / `--mint` (`#4ef0c4`) | `12.7:1` / `13.8:1` |

## Website typography, performance, and accessibility

- **System font stack only:** `ui-sans-serif, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif` and `ui-monospace, "SFMono-Regular", Menlo, Monaco, Consolas, monospace` with `font-variant-numeric: tabular-nums` on technical metadata and code.
- **Zero JS, zero third-party CDNs:** No JavaScript runtime, external font, analytics script, cookie, or service worker. All brand assets and media live under `site/` on the same origin under a strict CSP (`script-src 'self'; style-src 'self'`).
- **Radii and spacing:** `--radius: 0.75rem` for cards and media frames, `--radius-sm: 0.5rem` for buttons, code blocks, and controls. Interactive targets maintain at least `2.75rem` height.
- **Layout and zoom reflow:** The header stays non-sticky and the page avoids viewport height clipping so 200% to 400% browser zoom and narrow viewports remain scrollable without horizontal overflow.
- **Keyboard and screen-reader support:** Skip link targets `<main id="main-content" tabindex="-1">`, scrollable `<pre>` blocks expose `tabindex="0" role="region"` with explicit labels, `:focus-visible` uses a `3px` cyan outline, and `@media (forced-colors: active)` and `@media print` preserve borders and readability.
- **Motion safety:** The 32-second overview video plays only on demand (no `autoplay`). The catalog preview shows a static screenshot by default; the looping GIF sits inside an opt-in `<details>` disclosure with a `prefers-reduced-motion: reduce` poster fallback.

## Terminal UI (`src/tui/`)

- **Catalog picker (`catalog_view.rs`):** Keyboard-first navigation (`Up`/`Down` or `Ctrl+J`/`K`, type-to-filter fuzzy search via `nucleo-matcher` with `Ctrl+W`/`Ctrl+U` editing, collapsible categories via `Enter`/`Left`/`Right` and `Ctrl+G` jump, `Ctrl+V` view cycling, `Alt+Up`/`Down` or `Ctrl+Y`/`E` preview scrolling, and `?` key guide) with automatic fallback to `--plain` when stdout is not a TTY.
- **Fleet dashboard (`fleet_view.rs`):** Live per-host status table with phase, current tool, elapsed clock, `Upd / Warn / Fail / Defer` counters, `Waiting` barrier state while the local coordinator holds `transport-last` updates, compact narrow-width titles (including disconnected counts), and an expandable scrollable log drawer (`Enter`).
- **Accessibility and compatibility:** Respects `NO_COLOR`, `--plain`, and ASCII-only mode (`AIUP_ASCII=1` / `config.ascii`) so output stays readable on minimal terminals and over SSH.
- **Machine-readable output:** `--json` and `--events-jsonl` suppress terminal chrome and color escapes so scripts consume clean JSON.

## Copy rules

- Plain, direct sentences without em dashes or spaced en dashes. Use colons, commas, parentheses, or short sentences instead.
- Only verified facts and measured catalog counts (`showcase.json`, `docs/catalog.md`, and `site/catalog.json` synced via `aiup catalog --sync-docs`).
- Never hardcode release versions or catalog counts in `site/index.html`, `site/llms.txt`, or `README.md`.
