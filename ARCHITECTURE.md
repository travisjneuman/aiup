# aiup Architecture

aiup is a single native Rust binary (`Edition 2024`, MSRV `1.85`) that scans, checks, updates, installs, removes, and coordinates AI and developer tools across macOS, Linux, and Windows.

## Build and embedded catalog

`build.rs` reads `macos/catalog/manifest.tsv`, `catalog/platforms.tsv`, `catalog/categories.tsv`, and `catalog/tool-meta.tsv`, validates version parity (`# aiup-runtime-version:`), schema column counts, lifecycle values, and HTTPS doc URLs, and embeds a deflate-compressed JSON bundle (`OUT_DIR/catalog.deflate`) directly into the binary. `catalog/telemetry.tsv` documents per-tool telemetry opt-outs aligned with `src/engine/telemetry.rs`.

## Module boundaries

| Path | Responsibility |
| --- | --- |
| `src/main.rs`, `src/lib.rs` | Process startup, signal/terminal init, exit-code mapping |
| `src/cli/` | Clap command grammar (`mod.rs`), command dispatch, plain and `--json` output (`commands.rs`) |
| `src/catalog/` | Embedded TSV loader (`loader.rs`), public JSON/Markdown/showcase export (`export.rs`), local user recipes (`recipes.rs`) |
| `src/detect/` | Local tool inventory, version detection, ownership, duplicates, and PATH diagnostics |
| `src/providers/` | Platform and package-manager adapters (`macos_brew`, `macos_system`, `linux_system`, `win_system`, `lang_js`, `lang_dev`, `vendor_recipe`, `cua_driver`, `agent_browser_chrome`) |
| `src/engine/` | Update planner (`plan.rs`), check runner (`check.rs`), concurrent executor (`execute.rs`), preferences (`prefs.rs`), channels (`channels.rs`), cleanup (`cleanup.rs`), history (`history.rs`), self-update (`selfupdate.rs`), post-install telemetry opt-outs (`telemetry.rs`) |
| `src/fleet/` | Host list and Tailscale discovery (`mod.rs`), NDJSON event spool and `attach` framing (`protocol.rs`), batch SSH runner and reconnect coordinator (`runner.rs`) |
| `src/tui/` | Ratatui interactive catalog picker (`catalog_view.rs`) and live fleet dashboard (`fleet_view.rs`) |
| `src/platform/` | OS helpers (Unix sudo keepalive, Windows job objects/elevation, process runner, plist reader, terminal setup) |
| `src/net.rs`, `src/redact.rs` | Rustls HTTPS client, Ed25519 signature verification, output sanitization and secret redaction |
| `site/` | Static landing page (`aiup.neuman.dev`) and generated `catalog.json` |

## Execution flow

1. `Cli::parse_env` normalizes global flags and validates subcommand flag combinations.
2. `EngineContext::build` resolves platform paths, loads the embedded catalog and local user preferences (`exclusions`, `holds`, `groups`, `channels`, `recipes`).
3. `detect` scans local managers and PATH without sending inventory off the machine.
4. `plan` maps installed tools to ordered execution lanes (`System`, `Infra`, `User`, `TransportLast` so Tailscale updates run last).
5. `execute` runs steps with timeouts, output caps, and redaction, then calls `engine::telemetry::disable` for managed opt-outs.
6. `fleet` runs the same binary over batch SSH (`BatchMode=yes`, all forwarding disabled) using `--events-jsonl` detached workers so runs survive SSH drops and can be queried via `aiup fleet status` or `--json`.

## Release profiles

- `release`: size-optimized (`opt-level = "z"`, fat LTO, single codegen unit, stripped) for signed distribution binaries via `scripts/release-v2`.
- `release-fast`: inherits `release` with `opt-level = 2`, thin LTO, and 16 codegen units for fast local release builds.
