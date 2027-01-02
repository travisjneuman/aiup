# aiup Architecture

Up: [README](README.md) · [docs/README](docs/README.md) · [DESIGN](DESIGN.md).

aiup is a single native Rust binary (`Edition 2024`, MSRV `1.85`) that scans, checks, updates, installs, removes, and coordinates AI and developer tools across macOS, Linux, and Windows.

## Build & embedded catalog

`build.rs` reads `macos/catalog/manifest.tsv`, `catalog/platforms.tsv`, `catalog/categories.tsv`, and `catalog/tool-meta.tsv`, validates schema/version parity (`# aiup-runtime-version:`) and HTTPS URLs, and embeds a deflate-compressed JSON bundle (`OUT_DIR/catalog.deflate`). `catalog/telemetry.tsv` maps per-tool telemetry opt-outs aligned with `src/engine/telemetry.rs`. `aiup list`, `version`, `history`, and `logs` run offline with zero external runtime dependencies.

## System flow

```mermaid
flowchart LR
  CLI[src/cli] --> CTX[EngineContext]
  CAT[Embedded catalog + prefs] --> CTX
  CTX --> DET[src/detect] --> PLAN[src/engine/plan] --> EXEC[src/engine/execute]
  EXEC --> PROV[src/providers] & TEL[src/engine/telemetry] & REP[Report/History/JSON]
  CLI --> TUI[src/tui] & FLT[src/fleet SSH+NDJSON]
```

## Module boundaries

| Path | Responsibility |
| --- | --- |
| `src/main.rs`, `src/lib.rs` | Startup, signal/terminal setup, exit codes (`0`, `1`, `2`, `130`) |
| `src/cli/` | Clap grammar (`mod.rs`), dispatch, tables, and `--json` (`commands.rs`) |
| `src/catalog/` | Embedded TSV loader (`loader.rs`), export (`export.rs`), local recipes (`recipes.rs`) |
| `src/detect/` | Local inventory, version detection, package ownership, PATH duplicates, diagnostics |
| `src/providers/` | Platform/package adapters (`macos_brew`, `macos_system`, `linux_system`, `win_system`, `lang_js`, `lang_dev`, `vendor_recipe`, `cua_driver`, `agent_browser_chrome`) |
| `src/engine/` | Planner (`plan.rs`), concurrent checks (`check.rs`), executor (`execute.rs`), prefs/channels/cleanup/history/selfupdate/telemetry/npm PATH linking |
| `src/fleet/` | Host/Tailscale discovery (`mod.rs`), NDJSON spool + `attach` (`protocol.rs`), batch SSH runner (`runner.rs`) |
| `src/tui/` | Ratatui catalog picker (`catalog_view.rs`) and live fleet dashboard (`fleet_view.rs`) |
| `src/platform/` | OS helpers: Unix sudo keepalive, Windows job objects/elevation, subprocesses, plist, terminal |
| `src/net.rs`, `src/redact.rs` | Rustls HTTPS, Ed25519 verification, ETag/TTL disk cache, escape stripping, secret redaction |
| `src/paths.rs`, `src/config.rs` | Platform config/state/data/cache dirs (`AIUP_STATE_DIR`) and defaults |
| `site/` | Static landing page (`aiup.neuman.dev`) and generated `catalog.json` |

## Lifecycle, concurrency & security

1. `Cli::parse_env` -> `EngineContext::build` -> `detect` (local-only) -> `plan` (`System`, `Infra`, `User`, `TransportLast` so Tailscale never drops active SSH) -> `execute` (wall/idle timeouts, output caps, secret redaction, telemetry opt-out, private logs).
2. **Fleet:** batch SSH (`BatchMode=yes`, forwarding off) with detached `--events-jsonl` workers; local `TransportLast` waits until remote hosts finish.
3. **Performance:** bounded check pool (half cores clamped 2-6, `AIUP_CHECK_WORKERS`), parallel safe user lanes (`AIUP_PARALLEL=0` disables), singleflight TTL/ETag HTTP cache, streaming JSON parsers, `Arc` TUI log buffers.
4. **Security:** private `0700`/`0600` state dirs refusing symlinks ([docs/privacy.md](docs/privacy.md)); Ed25519-signed `self-update`; npm `--ignore-scripts` + provenance check; Homebrew bottle attestations; direct-exec SHA-256-approved `recipes.conf`; redacted output; never runs Homebrew `--zap` or deletes `~/Library`.
5. **Release profiles:** `release` (`opt-level="z"`, fat LTO, stripped, `scripts/release-v2`); `release-fast` (`opt-level=2`, thin LTO, 16 CGUs).
