# Recipes for tools outside the catalog | aiup

Up: [docs](README.md). Related: [scripting](scripting.md), [privacy](privacy.md).

A recipe tells aiup how to check and update one tool the catalog does not cover, such as Pi-hole or a vendor CLI with its own updater. You write it in a small text file. aiup runs it only after you approve it, and runs no shell for it.

Recipes work the same way on macOS, Linux, and Windows.

## Recipe setting

Recipes are on by default. Each new or changed recipe needs terminal approval before aiup can run it. You can approve it ahead of time with `aiup recipe approve [ID]`.

```bash
aiup settings recipes on     # use approved recipes
aiup settings recipes off    # leave recipes out
```

The setting is stored in `preferences.json`. A missing key means `on`.

## Where the file is

`aiup recipe path` prints it. The file is `recipes.conf` in the folder that holds `preferences.json`:

| System | File |
|---|---|
| macOS | `~/.local/share/aiup/recipes.conf` |
| Linux | `${XDG_CONFIG_HOME:-~/.config}/aiup/recipes.conf` |
| Windows | `%LOCALAPPDATA%\aiup\config\recipes.conf` |

With `AIUP_STATE_DIR` set, the file moves with the rest of aiup's state.

## Commands

| Command | What it does |
|---|---|
| `aiup recipe` or `aiup recipe list` | Prints each recipe's ID and status |
| `aiup recipe add ID` | Adds a template block for `ID`. Creates the file (mode 600) and its folder (mode 700) when needed |
| `aiup recipe approve [ID]` | Shows each new or changed recipe (or just `ID`) and asks before it may run. Needs a terminal |
| `aiup recipe path` | Prints the path to `recipes.conf` |

A status is one of `off` (recipes are off), `new`, `changed`, `approved`, `error: REASON`, or `other OS`.

The template from `aiup recipe add` has every line commented out except the header, `label`, and `os`, so it cannot run until you fill it in and approve it.

## A recipe

```ini
[pihole]
label    Pi-hole
os       linux
present  /usr/local/bin/pihole
version  /usr/local/bin/pihole -v
match    Core version is v?([0-9][0-9.]*)
update   /usr/local/bin/pihole -up
sudo     yes
timeout  900
```

A block starts with `[ID]`. The ID is 1 to 40 characters: lowercase letters, digits, and dashes, starting with a letter or digit. Each line after it is a key, one or more spaces or tabs, then the value. Lines that start with `#` and blank lines are ignored. Windows line endings (CRLF) are fine. aiup skips one UTF-8 byte order mark (BOM) at the start of the file.

| Key | Needed | Value |
|---|---|---|
| `label` | yes | The name shown for the tool, 1 to 60 printable characters |
| `os` | yes | `linux`, `windows`, or `macos`, or several separated by commas. On another system the recipe is ignored |
| `present` | yes | An absolute path to a file or folder. The recipe applies only when it exists; when it does not, the tool counts as not installed and a plain run shows no row for it |
| `version` | yes | A command that prints the installed version |
| `match` | yes | A pattern with one `( )` group. Group 1 of the first matching line of the output (stdout, then stderr, first 64 KiB) is the version |
| `latest` | no | A command that prints the newest version |
| `latest-match` | with `latest` | The same kind of pattern, for the `latest` output |
| `update` | yes | The command that updates the tool |
| `sudo` | no | `yes` or `no` (default `no`). `yes` runs the update through sudo. Not allowed on Windows: run aiup elevated instead |
| `timeout` | no | Seconds the update may take, 1 to 3600 (default 900). The version and latest commands always get 30 seconds |

Without `latest`, aiup treats the update command as an updater that checks for itself. A plain run runs it every time. `aiup check` shows such a tool as `unverified`, because there is no way to read the newest version.

### Commands

`version`, `latest`, and `update` are split into words on spaces and tabs. Put double quotes around a word that has spaces in it, such as `"C:\Program Files\Example\example.exe"`. Nothing else is special: there are no escapes, variables, `~`, wildcards, pipes, or redirections, and characters such as `$ ; | & < > '` and backslashes reach the program as typed. An unclosed double quote is an error.

The first word must be an absolute path to a program that exists. No word may hold a control character. aiup rejects these program names, with or without `.exe`, `.cmd`, `.bat`, or `.ps1`: `sh`, `bash`, `zsh`, `dash`, `ksh`, `mksh`, `fish`, `csh`, `tcsh`, `busybox`, `env`, `sudo`, `doas`, `su`, `pkexec`, `runas`, `cmd`, `powershell`, `pwsh`, `osascript`, `xargs`, `nohup`, `setsid`, `nice`, `timeout`, and `stdbuf`.

The list only catches obvious shell wrappers. A recipe runs exactly the commands you approve. Programs such as `python3` and `perl` can still run arbitrary code. Your approval is what lets those commands run.

Commands run in your home folder with no input. The update gets the terminal only when the recipe uses sudo and aiup runs in a terminal, so sudo can ask for your password. Output is redacted before aiup shows or logs it, as for every other tool.

### Patterns

`match` and `latest-match` use ASCII characters only and are evaluated by the same built-in regex engine across macOS, Linux, and Windows:

- plain characters and `.`
- bracket expressions such as `[0-9.]` or `[^ ]`, without classes like `[:digit:]` and without backslashes inside
- `*`, `+`, `?`, `{m}`, `{m,}`, and `{m,n}` after something to repeat
- one capture group `( )`, and `^` and `$`
- the escapes `\.` `\-` `\+` `\(` `\)` `\[` `\]` and `\\`

Inside brackets, a dash at the start (after an optional `^`) or end is literal. Anywhere else it must join two characters in a range like `a-z`. Ranges cannot share an endpoint. `[a-z0-9.-]` and `[-a]` are allowed. `[a-c-e]` and doubled `&&`, `~~`, `||`, or `--` inside brackets are refused.

aiup refuses `|` anywhere in a pattern. It also refuses other backslash escapes, `(?`, lookarounds, back-references, and non-greedy repeats such as `*?`. A pattern is at most 200 characters. aiup trims spaces and tabs from the captured version.

## Approval

Each recipe has a digest: the SHA-256 of its block with comment and blank lines removed and trailing spaces trimmed. aiup runs a recipe, including its version command, only when that digest matches the one you approved. A change to any non-comment line makes the recipe `changed`, and it waits for a new approval. Changing comments, blank lines, or trailing spaces does not.

Run `aiup recipe approve [ID]` in a terminal to review and approve new or changed recipes:

```text
Approve recipe pihole? [y/N]
```

Answering `y` records the digest. Without a terminal (fleet, cron, SSH without a terminal), an unapproved recipe is not run.

Approvals are kept in `recipes-approved.json` next to `recipes.conf`, readable only by you:

```json
{
  "schema": "aiup-recipes-approved-v1",
  "approved": {
    "pihole": "SHA256 OF THE BLOCK"
  }
}
```

## In runs, checks, and plans

A recipe's item ID is `usr:ID`, such as `usr:pihole`. It shows in plain runs, `aiup plan`, `aiup check`, and their JSON with the channel `recipe`.

```bash
aiup only usr:pihole             # run just this recipe
aiup exclude usr:pihole          # leave it out of plain runs
aiup hold usr:pihole 2026-12-31  # hold it through a date
```

A recipe does not change how anything else is updated. Catalog tools and packages are planned as if the recipe were not there, so do not write a recipe for a tool aiup already covers.

## Safety

- While recipes are off, aiup reads `recipes.conf` only in `aiup recipe` commands.
- On macOS and Linux, you must own both recipe files and the folder that holds them. Remove group and other write permissions with `chmod go-w`. aiup refuses symbolic links at those paths. On Windows, the files must be inside your user profile folder, and aiup refuses file links there too.
- `recipes.conf` must be a regular file of at most 64 KiB of UTF-8 text, with at most 100 recipes and lines of at most 1024 characters. A NUL byte, Unicode format character, or Unicode line or paragraph separator causes aiup to refuse the whole file. An unreadable or unsafe approvals file prevents aiup from saving an approval.
- A recipe with a mistake (an unknown key, a missing or repeated key, a bad value) is refused on its own, with its ID and line number. The others still load. Two recipes with the same ID are both refused.
- `sudo` runs only when the recipe sets `sudo yes`, and uses `sudo -n` when there is no terminal so it never hangs waiting for a password.
- Recipes stay on the computer they were written on. `aiup export` never includes them, `aiup import` never adds them, and `aiup fleet` never sends them to another computer. The approvals file never appears in logs.

## Use your own updater for a catalog tool

Some catalog tools need more care than their own update command gives them. An agent server, for example, should finish its running jobs before it restarts. If you have a script that handles this, aiup can run it in place of its own updater:

```bash
aiup settings updater hermes /full/path/to/update-hermes.sh
aiup settings updater hermes off    # use aiup's updater again
aiup settings updater               # show current settings
```

On Windows, a `.ps1` file runs in Windows PowerShell. On macOS and Linux the file must be executable.

- aiup still checks for new versions, and skips your script when the tool is already current. Pass `--force` to run it anyway.
- Your script can wait silently for a good moment. Other updates carry on meanwhile. aiup stops the script after two hours.
- If the file is missing, the tool is deferred. aiup does not fall back to its own updater.
- The setting stays on this computer. `aiup export` leaves it out.
- It covers tools aiup updates one at a time. A tool that comes with a system upgrade, such as an apt package, still updates with that upgrade.

The exit status decides the result: 0 is success, anything else is a failure. A script can say more by printing one line of JSON last:

```json
{"state": "held", "detail": "Two jobs are still running."}
```

`held` marks the tool deferred and `failed` marks it failed, both with your `detail` as the note. After any other state, aiup reads the installed version to report the result.
