# Scripting and moving to another Mac | aiup

How to use aiup from your own scripts: JSON output, exit status, and the export file that moves your setup to another Mac.

## Exit status

| Status | Meaning |
| --- | --- |
| 0 | Done. For `aiup check`, the check ran (updates may or may not be ready). |
| 1 | Something failed: a tool's update, a check that could not run, or a refused action. |
| 2 | A mistyped command, option or missing argument. aiup prints one line, such as `aiup: unknown command 'chek'. Run aiup help.` |
| 130 | Stopped with Ctrl-C. Finished tools are recorded; the rest are pending for `aiup resume`. |

## JSON output

`--json` works with update runs (`aiup`, `aiup full`, `aiup core`, `aiup only`, `aiup resume`, `aiup retry`, `aiup group run`) and with `aiup check` and `aiup group check`. On Linux and Windows it also works with `aiup plan`, `aiup system` and `aiup coverage --new`. The results go to stdout as one JSON document. Progress, notes and any prompt go to stderr, so a pipe gets only the JSON.

```bash
aiup check --json > check.json
aiup only wrangler --json | python3 -c 'import json,sys; print(json.load(sys.stdin)["counts"])'
```

Other commands refuse `--json` with exit status 2.

### `aiup check --json` (schema `aiup-check-v1`)

```json
{
  "schema": "aiup-check-v1",
  "mode": "check",
  "duration": 4,
  "interrupted": false,
  "counts": {"update": 2, "current": 40, "unverified": 1},
  "tools": [
    {"tool": "wrangler", "result": "update", "installed": "4.42.0", "latest": "4.43.1", "note": "", "warning": false}
  ]
}
```

`result` is one of `update`, `current`, `self-updated` (the app updated itself), `unverified` (no read-only source could confirm it; a normal run still updates it), `deferred` (a recipe still needs approval), `skipped` (held, excluded or managed elsewhere) and `absent`.

### Update runs (schema `aiup-run-v1`)

```json
{
  "schema": "aiup-run-v1",
  "mode": "update",
  "duration": 182,
  "interrupted": false,
  "counts": {"updated": 3, "unchanged": 39},
  "log": "/Users/you/.local/share/aiup/logs/update-20261013-090000.AbC123",
  "tools": [
    {"tool": "wrangler", "result": "updated", "before": "4.42.0", "after": "4.43.1", "note": "", "warning": false, "duration": 21}
  ]
}
```

`result` is one of `updated`, `installed`, `unchanged`, `downgraded`, `failed`, `deferred` (an open app, or an npm release that needs your OK), `cancelled`, `pending` (not reached), `skipped`, `cleaned`, `self-updated`, `unverified` and `planned` (with `--dry-run`). `warning` is true when the tool's log has a warning worth a look; `aiup attention` explains it. The numbers above are examples.

### Linux and Windows

aiup on Linux and Windows uses the same check and run schemas. It adds these fields to both.

- `platform` at the top level: `linux` or `windows`.
- `channel` on each tool: the install channel aiup used or checked there, such as `apt`, `winget` or `npm`. It's an empty string when there isn't one.

The run record saved beside each update log (`<log>.json`) carries both fields too. A step that needs sudo or Windows approval and couldn't get it is `deferred`, with a note that says what to do.

#### User recipes

A recipe you wrote yourself ([recipes](recipes.md)) shows up with the item ID `usr:<ID>`, such as `usr:pihole`, and the channel `recipe`, in run and check JSON alike. A new or changed recipe that still needs approval is `deferred` in a run, `aiup check` and `aiup plan`, with the note `New or changed recipe: approve it with aiup recipe approve ID in a terminal.` A recipe without a `latest` command is `unverified` in `aiup check`.

```json
{"tool": "usr:pihole", "channel": "recipe", "result": "updated", "before": "6.1", "after": "6.2", "note": "", "warning": false, "duration": 40}
```

#### New since the last run

After a plain `aiup` run, aiup compares what it sees installed (catalog tools, `pkg:<manager>:<name>` packages and `det:<source>:<key>` detected items) with what the last plain run saw. When something new turned up it prints one line, such as `3 new since the last run: aiup coverage --new`, and says nothing when nothing is new. With `--json` the line becomes a field:

```json
"since_last_run": {"first": false, "new": ["pkg:npm:serve"], "gone": []}
```

`first` is true on the first run that saves a snapshot; `new` and `gone` are empty then. The field is left out of named runs (`aiup only`, `aiup resume`, `aiup retry`, groups), dry runs and runs stopped with Ctrl-C. The snapshot is `inventory-seen.json` in aiup's state folder, readable only by you. It holds item ids and the time it was saved, and it never leaves your computer.

#### `aiup coverage --new --json` (schema `aiup-coverage-new-v1`)

```json
{
  "schema": "aiup-coverage-new-v1",
  "platform": "linux",
  "first": false,
  "since": 1795852800,
  "saved": false,
  "new": [
    {"id": "pkg:npm:serve", "name": "serve", "action": "lane", "suggestion": "turn on the npm lane: aiup settings extras npm auto", "command": "aiup settings extras npm auto"}
  ],
  "gone": [{"id": "det:path:oldtool"}]
}
```

It compares with the snapshot the last plain run saved and leaves that snapshot alone. With no snapshot yet, `first` is true, it saves one, and `saved` says whether that worked. `since` is the snapshot's time in seconds since 1970, or null. `action` is one of `none` (a plain run already updates it), `lane` (turn on that package manager's lane), `system` (`aiup system` updates it), `recipe` (add a recipe with `aiup recipe add ID`) or `catalog` (ask for a catalog entry on the issue page). `command` is the command or link to use, or an empty string.

#### Pending system updates in checks and plans

On Linux and Windows, a plain `aiup check` and `aiup plan` list pending system updates using each manager's read-only source. Listings can depend on the manager's cached metadata or be unavailable in the current session.

| Manager | Read with |
| --- | --- |
| pacman | `checkupdates` from pacman-contrib, which syncs into a private copy of the databases. aiup never runs `pacman -Sy` on its own. Without pacman-contrib it says the list can't be read. AUR packages aren't in it. |
| apt | `apt list --upgradable`, from the package lists as the last `apt-get update` left them |
| dnf | `dnf -C check-update`, from the cached metadata (exit 100 means updates) |
| zypper | `zypper --no-refresh list-updates`, from the cached metadata |
| Windows Update | The built-in Windows Update Agent lists pending software updates by title |

With `--json` they go in `system_updates`, one entry per manager. Checks use `aiup-check-v1`. Plans use `aiup-plan-v1` and add a `checked` flag for the tool check.

```json
"system_updates": [
  {"manager": "pacman", "channel": "pacman", "listed": true, "count": 1, "updates": [{"name": "linux", "installed": "6.17.8.arch1-1", "latest": "6.17.9.arch1-1"}], "note": "Checked against the mirrors with checkupdates in the last 15 minutes."}
]
```

`listed` is false when the list could not be read, and `note` says why. Unavailable version fields are empty strings. Named checks omit `system_updates`. Update runs in `report` mode can also include the field.

#### System runs, reboots and service restarts

A plain run handles available system managers first, with rows named `system:MANAGER`. Resume and retry pick eligible saved system rows along with saved tool work. Use `aiup system` for just the system managers. With the default `auto` setting or with `--yes`, that command skips the confirmation. With `ask` or `report`, it otherwise asks once and needs a terminal. Without a terminal, sudo runs as `sudo -n`.

When a system or firmware upgrade runs and aiup has a reboot signal to read, it prints one of these lines:

- `Reboot needed: ` and a short reason
- `No reboot needed.`
- `Could not tell if a reboot is needed: ` and what is missing

Services that need a restart follow on one line, `Services to restart: ...`. aiup never reboots or restarts anything. It reads:

| System | Signals |
| --- | --- |
| Debian, Ubuntu | `/var/run/reboot-required` and its `.pkgs` list, then `needrestart -b -r l` (list only) when installed. needrestart runs as you, so it can miss services other users run. Plain Debian without needrestart can't tell. |
| Arch | The running kernel (`uname -r`) has no `/usr/lib/modules/<release>` folder any more |
| Fedora | `dnf needs-restarting -r` (exit 1 with "Reboot is required") and `-s` for services. It comes with dnf-plugins-core. |
| openSUSE | `/run/reboot-needed` and `zypper needs-rebooting` (exit 102) |
| Linux firmware | fwupd device and update history states for firmware waiting to apply at the next boot |
| Windows Update | The installer result and the Windows Update Agent's restart status |

The lines go to stderr. JSON from a plain run or `aiup system` includes a `reboot` field. It is null when no applicable reboot status was collected.

```json
"reboot": {"needed": true, "reason": "the running kernel 6.17.8-arch1-1 is no longer installed", "services": []}
```

`needed` is true, false, or null when aiup could not tell.

When `aiup system --json` stops before it runs anything (no system package manager here, no terminal to ask in, or you answered no), stdout still gets one small run document, so a pipe always gets JSON. It has an empty `tools` list, empty `counts`, `reboot` null, and two fields only this case has: `exit_code` (the exit status aiup ends with) and `note` (the same short reason printed on stderr):

```json
{"schema": "aiup-run-v1", "mode": "update", "platform": "linux", "duration": 0, "interrupted": false, "counts": {}, "tools": [], "exit_code": 1, "note": "aiup system needs a terminal; run aiup in a terminal.", "reboot": null}
```

## Notifications

`aiup notify` prints one summary line and shows a macOS notification when updates are ready. See [notify.md](notify.md) for cron and launchd examples.

## Apple software and App Store updates (macOS)

A plain run checks Apple software updates through `softwareupdate` and installs eligible updates by default. `aiup check` and `aiup plan` show them as `sw:` items. The ID contains the URL-encoded update label. Check and run JSON carry them in the tool rows. Major macOS upgrades stay listed for you to install in System Settings. When an installed update calls for a restart, aiup prints `Reboot needed to finish macOS updates.` Restart the Mac when you're ready.

Install `mas` with `brew install mas` and sign in to the App Store app to update its apps. The lane defaults to `auto`. Use `aiup settings mas report` to list updates or `aiup settings mas off` to skip them. App IDs look like `mas:APPID`. Linux and Windows ignore these IDs when importing preferences from a Mac.

## Export and import

```bash
aiup export my-mac.json      # save this Mac's setup (never overwrites an existing file)
aiup export                  # or print it to stdout
aiup import my-mac.json --dry-run   # on the other Mac: show what it would add
aiup import my-mac.json             # show it, ask once, then install
```

The export file (schema `aiup-export-v1`) holds:

- `tools`: the catalog tools installed here
- `homebrew.formulae`: the Homebrew formulae you installed yourself (from `brew leaves --installed-on-request`, so dependencies are left out), apart from the ones the catalog already covers
- `homebrew.casks`: the Homebrew apps installed here that the catalog does not cover
- `preferences`: your exclusions, holds, named groups and cleanup setting

It has no paths, host names or account details. The file is written readable only by you.

`aiup import` changes nothing until you answer yes:

1. It lists the tools, Homebrew formulae and apps that are missing on this Mac, any third-party Homebrew taps they come from, and the preferences it will add.
2. Tools already here are left as they are. A tool excluded in the file or on this Mac is not installed. IDs this version of aiup does not know are listed and skipped.
3. After you confirm, it adds the preferences (exclusions are added, the later of two hold dates wins, a group with the same name is replaced, the cleanup setting is taken from the file when the exporting Mac had chosen one), installs the Homebrew formulae and apps, then installs the catalog tools the same way `aiup only` does, with the usual report.

It needs a terminal for the question. An import file must be under 1 MiB.
