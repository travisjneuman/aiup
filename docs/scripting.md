# Scripting and moving to another computer | aiup

How to use aiup from your own scripts across macOS, Linux, and Windows: JSON output, exit status, and portable export/import files.

## Exit status

| Status | Meaning |
| --- | --- |
| 0 | Done. For `aiup check`, the check completed (updates may or may not be ready). |
| 1 | Something failed: a tool update, a check that could not run, or a refused action. |
| 2 | Invalid command, option, or missing argument. aiup prints one error line. |
| 130 | Stopped with Ctrl-C. Finished tools are recorded; the rest stay pending for `aiup resume`. |

## Saved runs

`aiup history --latest` prints the first entry from `aiup history`. Logs are sorted by modification time, newest first. If the newest log has no readable report, the entry says `Legacy log`.

`aiup history --latest codex` skips logs without a matching tool and shows every matching row from the first run it finds. If nothing matches, aiup prints `No matching saved runs.` and exits successfully. The command's exit status tells you whether aiup could list history. Read the run status and tool counts to see how the update went.

## JSON output

`--json` works across macOS, Linux, and Windows with:

- Update runs: `aiup`, `aiup update`, `aiup full`, `aiup core`, `aiup only`, `aiup npm-update`, `aiup resume`, `aiup retry`, `aiup group run`
- Read-only checks and plans: `aiup check`, `aiup group check`, `aiup plan`
- System lane: `aiup system`
- Fleet commands: `aiup fleet` (`update`, `check`, `plan`, `doctor`, `attention`, `resume`, `retry`, `version` use schema `aiup-fleet-v1`; `list`, `discover`, and `status` use `aiup-fleet-list-v1`, `aiup-fleet-discover-v1`, and `aiup-fleet-status-v1`)
- Inventory and catalog exports: `aiup inventory`, `aiup catalog`

The JSON document goes to stdout. Progress, notes, and prompts go to stderr so a pipe receives only JSON. Other commands (including `aiup coverage`) reject `--json` with exit status 2.

```bash
aiup check --json > check.json
aiup only wrangler --json | python3 -c 'import json,sys; print(json.load(sys.stdin)["counts"])'
```

### `aiup check --json` (`aiup-check-v1`) and `aiup plan --json` (`aiup-plan-v1`)

```json
{
  "schema": "aiup-check-v1",
  "mode": "check",
  "platform": "macos",
  "duration": 4,
  "interrupted": false,
  "checked": true,
  "counts": {"available": 1, "unchanged": 40, "unverified": 1},
  "tools": [
    {
      "tool": "wrangler",
      "channel": "npm",
      "result": "available",
      "installed": "4.42.0",
      "latest": "4.43.1",
      "note": "",
      "warning": false,
      "release_notes": "https://github.com/cloudflare/workers-sdk/releases",
      "hint": null
    }
  ],
  "system_updates": []
}
```

`result` is one of `available`, `planned` (in `plan` mode), `unchanged`, `unverified` (no read-only source could confirm it), or `skipped` (held, excluded, or not installed when named explicitly). `plan` uses schema `aiup-plan-v1` and `"mode": "plan"`.

### Update runs (`aiup-run-v1`)

```json
{
  "schema": "aiup-run-v1",
  "mode": "update",
  "platform": "macos",
  "duration": 182,
  "interrupted": false,
  "counts": {"updated": 1, "unchanged": 39},
  "log": "/Users/you/.local/share/aiup/logs/update-20261212-090000.abc123.log",
  "tools": [
    {
      "tool": "wrangler",
      "channel": "npm",
      "result": "updated",
      "before": "4.42.0",
      "after": "4.43.1",
      "note": "",
      "warning": false,
      "duration": 21
    }
  ],
  "since_last_run": null,
  "system_updates": [],
  "reboot": null,
  "freed_bytes": 0,
  "exit_code": 0,
  "note": ""
}
```

`result` is one of `updated`, `installed`, `removed`, `unchanged`, `downgraded`, `failed`, `deferred` (for example an open app, missing sudo/elevation, or an npm release that needs provenance confirmation), `cancelled`, `pending`, `skipped`, `cleaned`, `self-updated`, `unverified`, or `planned` (with `--dry-run`). `warning` is true when provider output contained a warning worth reviewing.

The saved run record beside each update log (`<log>.json`) uses the same structure.

### Fleet runs (`aiup-fleet-v1`)

`aiup fleet --json` supports `update`, `check`, `plan`, `doctor`, `attention`, `resume`, `retry`, and `version` using schema `aiup-fleet-v1`. `summary.drifted_hosts` counts hosts with updates, warnings, failures, deferrals, reboot requirements, or non-zero exits, and `summary.has_drift` is `true` when any host drifted or the fleet exited non-zero.

```json
{
  "schema": "aiup-fleet-v1",
  "command": "check",
  "dry_run": false,
  "exit_code": 0,
  "fleet_dir": "/path/to/aiup/fleet",
  "summary": {
    "total": 2,
    "done": 2,
    "failed": 0,
    "could_not_connect": 0,
    "disconnected_active": 0,
    "updated": 1,
    "warnings": 0,
    "failed_tools": 0,
    "deferred": 0,
    "reboot_needed": 0,
    "drifted_hosts": 1,
    "has_drift": true
  },
  "hosts": [
    {
      "host": "laptop",
      "is_local": true,
      "run_id": "20261212-090000-abc123",
      "phase": "done",
      "drifted": true,
      "elapsed_secs": 6,
      "updated": 1,
      "warnings": 0,
      "failed": 0,
      "deferred": 0,
      "reconnected": false,
      "reboot_needed": false,
      "deferred_reasons": [],
      "summary_note": "",
      "exit_code": 0
    }
  ]
}
```

`aiup fleet list --json`, `aiup fleet discover --json`, and `aiup fleet status --json` use `aiup-fleet-list-v1`, `aiup-fleet-discover-v1`, and `aiup-fleet-status-v1`.

### User recipes

A recipe you approved ([recipes](recipes.md)) uses the item ID `usr:<ID>` (such as `usr:pihole`) and channel `recipe` in run, check, and plan JSON. A recipe without a `latest` command reports `unverified` in `aiup check`.

```json
{"tool": "usr:pihole", "channel": "recipe", "result": "updated", "before": "6.1", "after": "6.2", "note": "", "warning": false, "duration": 40}
```

### New since the last run

After a plain `aiup` run, aiup compares what is installed (catalog tools, `pkg:<manager>:<name>` packages, and `det:<kind>:<name>` detected items) with the snapshot saved by the last plain run (`inventory-seen.json` in the state directory). In run JSON, this appears under `since_last_run`:

```json
"since_last_run": {
  "schema": "aiup-coverage-new-v1",
  "platform": "linux",
  "first": false,
  "since": "2026-12-01T12:00:00Z",
  "saved": "2026-12-12T12:00:00Z",
  "new": [{"id": "pkg:npm:serve", "source": "npm", "label": "serve", "population": "packages", "version": "14.2.4"}],
  "gone": []
}
```

Run `aiup coverage --new` for a plain-text summary of items added since the last plain run. (`aiup coverage` is plain text only and does not accept `--json`.)

### Pending system updates in checks and plans

A plain `aiup check` and `aiup plan` also inspect pending system updates using each manager's read-only source:

| Manager | Read with |
| --- | --- |
| macOS `softwareupdate` | `/usr/sbin/softwareupdate --list` (and `mas outdated` when `mas` is enabled) |
| pacman | `checkupdates` from `pacman-contrib` (never runs `pacman -Sy` on its own) |
| apt | `apt list --upgradable` from existing local package lists |
| dnf | `dnf -C check-update` from cached metadata |
| zypper | `zypper --no-refresh list-updates` from cached metadata |
| Windows Update | Built-in Windows Update Agent listing pending updates |

In JSON, these entries appear in `system_updates`. Named checks (`aiup check TOOL`) omit `system_updates`.

### System runs, reboots, and service restarts

A plain run handles available system managers first (`system:MANAGER`). `aiup resume` and `aiup retry` include eligible saved system rows alongside tool work. Use `aiup system [--yes]` for just the system update lane. With the default `auto` setting or with `--yes`, `aiup system` runs without prompting; with `ask` or `report`, it asks once in a terminal. Without a terminal, `sudo` runs as `sudo -n`.

When a system or firmware upgrade runs and a reboot signal is available, aiup reports it in the table output and in the `reboot` field of run JSON (`needed`, `reason`, and `services`). aiup never reboots computers or restarts services.

| System | Signals |
| --- | --- |
| macOS | `softwareupdate` restart indicators |
| Debian, Ubuntu | `/var/run/reboot-required` and its `.pkgs` list, plus `needrestart -b -r l` when installed |
| Arch | The running kernel (`uname -r`) no longer has `/usr/lib/modules/<release>` |
| Fedora | `dnf needs-restarting -r` and `-s` (from `dnf-plugins-core`) |
| openSUSE | `/run/reboot-needed` and `zypper needs-rebooting` |
| Linux firmware | `fwupd` updates waiting for next boot |
| Windows Update | Windows Update Agent restart status |

In `ask` or `report` mode, `aiup system --json` requires `--yes` to apply updates. Without confirmation, it returns an `aiup-run-v1` document with an empty tool list.

```json
{"schema": "aiup-run-v1", "mode": "system", "platform": "linux", "duration": 0, "interrupted": false, "counts": {}, "log": null, "tools": [], "since_last_run": null, "system_updates": [], "reboot": null, "freed_bytes": 0, "exit_code": 1, "note": "aiup system --json needs --yes"}
```

## Notifications

`aiup notify` prints one summary line and shows a desktop notification on macOS, Linux, or Windows when updates are ready. See [notify.md](notify.md) for scheduling examples.

## Apple software and App Store updates (macOS)

A plain macOS run checks Apple software updates through `softwareupdate` and installs eligible updates by default. Major macOS upgrades stay listed for you to install in System Settings.

On Apple silicon, macOS updates can also ask for your Mac password. When aiup has no terminal to show that prompt (`aiup fleet`, `--json`, `--events-jsonl`), it installs the other Apple updates, such as Command Line Tools, and reports `system:softwareupdate` as `deferred`. Install macOS in System Settings, or run `aiup system` in a terminal and type the password there.

Install `mas` with `brew install mas` and sign in to the Mac App Store to update App Store apps (`mas:APPID`). The lane defaults to `auto`; use `aiup settings mas report` to list updates or `aiup settings mas off` to skip them. Linux and Windows ignore `mas:` IDs when importing preferences exported from macOS.

## Export and import

```bash
aiup export my-setup.json            # save setup to a new file (never overwrites)
aiup export                          # print export JSON to stdout
aiup import my-setup.json --dry-run  # preview what would be merged and installed
aiup import my-setup.json            # preview, confirm once, then apply
```

The export file (schema `aiup-export-v1`) holds:

- `tools`: installed portable catalog tools
- `packages`: installed extra packages grouped by package manager
- `homebrew.formulae` and `homebrew.casks`: Homebrew extras outside the catalog (when present)
- `preferences`: exclusions, holds, named groups, extras settings, and update settings (`cleanup`, `system`, `mas`, `aur`, `recipes`, `sudo`)

Local recipes (`usr:`), updater scripts set with `aiup settings updater`, file paths, hostnames, and account credentials are never included. Export files are created with private permissions (`0600` on Unix) and never overwrite an existing file.

`aiup import` changes nothing until you confirm in a terminal (or preview with `--dry-run`):

1. It reads the export file (must be under 1 MiB and schema `aiup-export-v1`), filters out platform-inapplicable IDs (such as `mas:` or `bc:` on non-macOS systems), and previews missing tools to install.
2. Already-installed tools stay untouched, and excluded tools are skipped.
3. After you confirm, it merges preferences (adding exclusions, keeping the later hold date, updating groups and settings) and installs missing tools through their configured providers.
