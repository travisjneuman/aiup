# aiup Architecture

Up: [README](README.md) · [docs/README](docs/README.md) · [DESIGN](DESIGN.md).

aiup is a single native Rust binary (`Edition 2024`, MSRV `1.85`) that scans, checks, updates, installs, removes, and coordinates AI and developer tools across macOS, Linux, and Windows.

## Build and embedded catalog

`build.rs` reads `macos/catalog/manifest.tsv`, `catalog/platforms.tsv`, `catalog/categories.tsv`, and `catalog/tool-meta.tsv`, checks version parity (`# aiup-runtime-version:`), schema column counts, lifecycle values, and HTTPS doc URLs, and embeds a deflate-compressed JSON bundle (`OUT_DIR/catalog.deflate`) directly into the binary. `catalog/telemetry.tsv` tracks per-tool telemetry opt-outs aligned with `src/engine/telemetry.rs`.

Because the catalog is compiled into the binary, `aiup list`, `aiup version`, `aiup history`, and `aiup logs` open offline with zero external runtime dependencies (no Bash, Python, or `fzf`).

## System flow

```mermaid
flowchart LR
  CLI[src/cli] --> CTX[EngineContext]
  CAT[Embedded catalog + prefs] --> CTX
  CTX --> DET[src/detect]
  DET --> PLAN[src/engine/plan]
  PLAN --> EXEC[src/engine/execute]
  EXEC --> PROV[src/providers]
  EXEC --> TEL[src/engine/telemetry]
  EXEC --> REP[Report / History / JSON]
  CLI --> TUI[src/tui]
  CLI --> FLT[src/fleet SSH + NDJSON]
```

## Module boundaries

| Path | Responsibility |
| --- | --- |
| `src/main.rs`, `src/lib.rs` | Process startup, signal and terminal setup, exit-code mapping (`0`, `1`, `2`, `130`) |
| `src/cli/` | Clap command grammar (`mod.rs`), command dispatch, plain tables, and `--json` output (`commands.rs`) |
| `src/catalog/` | Embedded TSV loader (`loader.rs`), public JSON/Markdown/showcase export (`export.rs`), local user recipes (`recipes.rs`) |
| `src/detect/` | Local tool inventory, version detection, package ownership, PATH duplicates, and diagnostics |
| `src/providers/` | Platform and package-manager adapters (`macos_brew`, `macos_system`, `linux_system`, `win_system`, `lang_js`, `lang_dev`, `vendor_recipe`, `cua_driver`, `agent_browser_chrome`) |
| `src/engine/` | Planner (`plan.rs`), concurrent check runner (`check.rs`), executor (`execute.rs`), preferences (`prefs.rs`), channels (`channels.rs`), cleanup (`cleanup.rs`), history (`history.rs`), self-update (`selfupdate.rs`), post-install telemetry opt-outs (`telemetry.rs`), npm PATH linking (`npm_path.rs`) |
| `src/fleet/` | Host list and Tailscale discovery (`mod.rs`), NDJSON event spool and `attach` framing (`protocol.rs`), batch SSH runner and reconnect coordinator (`runner.rs`) |
| `src/tui/` | Ratatui interactive catalog picker (`catalog_view.rs`) and live fleet dashboard (`fleet_view.rs`) |
| `src/platform/` | OS helpers: Unix sudo keepalive (`unix.rs`), Windows job objects and elevation (`windows.rs`), subprocess runner (`proc.rs`), plist reader (`plist.rs`), terminal setup (`term.rs`) |
| `src/net.rs`, `src/redact.rs` | Rustls HTTPS client, Ed25519 signature verification, HTTP ETag/TTL disk cache, terminal escape stripping, and secret redaction |
| `src/paths.rs`, `src/config.rs` | Platform state, config, data, cache, and runtime directory resolution (`AIUP_STATE_DIR` override) and env/config defaults |
| `site/` | Static landing page (`aiup.neuman.dev`) and generated `catalog.json` |

## Execution lifecycle

1. `Cli::parse_env` normalizes global flags and checks subcommand flag combinations.
2. `EngineContext::build` resolves platform paths, loads the embedded catalog (`Arc`-shared across views), and reads local preferences (`exclusions`, `holds`, `groups`, `channels`, `recipes`, custom updaters).
3. `detect` scans local package managers, app bundles, and PATH without sending inventory off the computer.
4. `plan` maps installed tools to ordered execution lanes: `System`, `Infra`, `User`, and `TransportLast` (so Tailscale updates run last and do not drop active SSH sessions).
5. `execute` runs steps with per-step wall timeouts, idle watchdogs, output size caps, and secret redaction, then calls `engine::telemetry::disable` for managed opt-outs and writes private run logs (`update-<stamp>.<hex>.log` and `.log.json`).
6. `fleet` runs the same binary over batch SSH (`BatchMode=yes`, all forwarding disabled) using `--events-jsonl` detached workers so runs continue if SSH drops. The local coordinator holds its `TransportLast` work in a `Waiting` barrier until remote hosts finish.

## Performance and concurrency

- **Bounded worker pools:** Read-only version checks run concurrently (half the CPU cores, clamped to 2 to 6 workers; `AIUP_CHECK_WORKERS` overrides). User-space package lanes run concurrently where safe (`AIUP_PARALLEL=0` forces sequential execution).
- **HTTP cache and streaming parsers:** `net.rs` short-circuits fresh TTL cache hits with per-URL singleflight coalescing and ETag revalidation. Homebrew API JSON and PyPI `/pypi/<pkg>/json` responses stream incrementally to keep memory use low.
- **TUI responsiveness:** `aiup list` opens immediately from local inventory and streams remote version checks in the background into the virtual Updates category. Fleet snapshots share `Arc` log buffers to keep dashboard redraws lightweight.

## Security and local boundaries

- **Local-only state:** Config, logs, fleet output, and caches live under private directories (`0700` dirs, `0600` files on Unix) and refuse symlinks at state paths. See [docs/privacy.md](docs/privacy.md).
- **Signed self-updates:** `aiup self-update` fetches `release-v2.json`, `SHA256SUMS`, and `SHA256SUMS.sig` from GitHub Releases, verifies the Ed25519 signature against the pinned public key and SHA-256 digests, validates archive entries, and atomically replaces the binary.
- **Supply-chain controls:** npm updates pass `--ignore-scripts` by default and check for dropped provenance; Homebrew enables bottle attestation verification when `gh` is signed in; local recipes (`recipes.conf`) execute directly without a shell and require per-block SHA-256 approval in a terminal.
- **Output redaction:** Subprocess and fleet output strips terminal control/bidi sequences and masks URL credentials, `Authorization` headers, and common secret token shapes (`***`) before display or disk writes.
- **Cleanup safety:** Open macOS apps are deferred; aiup never passes Homebrew `--zap` and never deletes files under `~/Library`.

## Release profiles

- `release`: size-optimized (`opt-level = "z"`, fat LTO, single codegen unit, stripped) for signed distribution binaries built by `scripts/release-v2`.
- `release-fast`: inherits `release` with `opt-level = 2`, thin LTO, and 16 codegen units for fast local release builds.
