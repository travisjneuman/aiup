# aiup Design System

aiup has two visual surfaces: the terminal UI (Ratatui + plain CLI output) and the static website (`site/`, published at `aiup.neuman.dev`). Both follow the same restrained, high-contrast dark palette and plain-spoken copy style.

## Website palette and tokens (`site/styles.css`)

| Token | Value | Role |
| --- | --- | --- |
| `--navy` | `#0b0c23` | Page background |
| `--surface` | `#121436` | Card and panel surfaces |
| `--surface-strong` | `#171a44` | Elevated controls and active states |
| `--border` | `rgba(154, 160, 212, 0.26)` | Default hairline borders |
| `--border-strong` | `rgba(77, 224, 255, 0.48)` | Focused and highlighted edges |
| `--mist` | `#eef0ff` | Primary body text |
| `--muted` | `#b8bde8` | Secondary labels and metadata |
| `--cyan` | `#4de0ff` | Primary links and interactive accents |
| `--mint` | `#4ef0c4` | Hover accents and positive status |
| `--purple` | `#c084fc` | Subtle ambient glow accents |

## Typography and privacy

- **System font stack only:** `ui-sans-serif, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif` and `ui-monospace, "SFMono-Regular", Menlo, Monaco, Consolas, monospace`.
- **Zero third-party font or asset CDNs:** all icons, OG images, and media live under `site/` and are served from the same origin.
- **Radii:** `--radius: 0.75rem` for containers, `--radius-sm: 0.5rem` for compact controls and inline code badges.

## Terminal UI (`src/tui/`)

- **Catalog picker:** keyboard-first navigation (`Up`/`Down`, `/` fuzzy search via `nucleo-matcher`, category tabs, detail pane) with automatic fallback to `--plain` when stdout is not a TTY.
- **Fleet dashboard:** live per-host status table with phase, current tool, elapsed clock, `Upd / Warn / Fail / Defer` counters, and an expandable scrollable log drawer (`Enter`).
- **Accessibility and compatibility:** respects `NO_COLOR`, `--plain`, and ASCII-only mode (`AIUP_ASCII=1` / `config.ascii`) so output stays readable on minimal terminals and over SSH.
- **Machine-readable output:** `--json` and `--events-jsonl` suppress terminal chrome and color escapes so scripts consume clean JSON.

## Copy rules

- Plain, direct sentences without em dashes. Use colons, commas, parentheses, or short sentences instead.
- Only verified facts and measured catalog counts (`showcase.json` synced via `aiup catalog --sync-docs`).
