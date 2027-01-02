# aiup fleet

Up: [docs](README.md). Related: [scripting](scripting.md), [install](install.md).

`aiup fleet` runs aiup on this computer and on every remote computer in your fleet list at the same time. It works across macOS, Linux, and Windows, and any computer can start a run. Plain `aiup` on each computer still updates only that computer.

```bash
aiup fleet add desk laptop pi       # SSH hosts or aliases, saved on this computer only
aiup fleet                          # update this computer and the three others
aiup fleet check                    # see what each one has waiting, changes nothing
aiup fleet --dry-run                # preview what each one would do
```

## How it reaches other computers

aiup uses the `ssh` binary already installed on your system in batch mode (`BatchMode=yes`), so a host that would ask for a password or an unknown host key fails right away instead of hanging. Anything SSH can reach works: a LAN, a VPN, a tailnet, or the internet. Your `~/.ssh/config` aliases, users, ports, keys, and jump hosts apply.

For its own connections, fleet explicitly disables agent forwarding (`ForwardAgent=no`), X11 forwarding (`ForwardX11=no`), port forwarding (`ClearAllForwardings=yes`), `LocalCommand` (`PermitLocalCommand=no`), connection sharing (`ControlMaster=no`, `ControlPath=none`), and remote pseudo-terminal allocation (`-T`). It sends a keepalive every 15 seconds and drops a host after three missed keepalives (`ConnectTimeout=15`).

Each remote computer needs:

- `aiup` installed and available on the `PATH` of a non-interactive SSH session. Check with `ssh HOST aiup version`. On Linux hosts whose non-interactive SSH sessions do not load `~/.local/bin` from shell profiles, place or symlink `aiup` in a standard system directory such as `/usr/local/bin/aiup`. See [install.md](install.md), [linux/README.md](../linux/README.md), and [windows/README.md](../windows/README.md).
- Key-based SSH login that works without an interactive prompt.

aiup never opens a network port, runs a background service, or stores SSH credentials.

## The fleet list

The fleet list is a plain text file with one SSH host or alias per line (at most 64 hosts, 64 KiB). `#` starts a comment.

| System | File |
| --- | --- |
| macOS | `~/.local/share/aiup/fleet-hosts` |
| Linux | `${XDG_CONFIG_HOME:-~/.config}/aiup/fleet-hosts` |
| Windows | `%LOCALAPPDATA%\aiup\config\fleet-hosts` |

Set `AIUP_FLEET_FILE` to use another file. Host entries may contain only ASCII letters, digits, and `. _ @ -` (and `::1`), and cannot start with `-`, so an entry can never be parsed as an SSH option.

```bash
aiup fleet list                     # print saved fleet hosts
aiup fleet add HOST...              # add hosts
aiup fleet remove HOST...           # remove hosts
```

This computer always runs locally when included by the active filter (`--only` / `--exclude`). If the fleet list also names this computer (by hostname, SSH `HostName`, or Tailscale name), aiup runs it locally instead of over SSH, so you can share the same host list across your machines.

## Finding computers with Tailscale

Tailscale is optional. When the Tailscale CLI is installed and running, `aiup fleet discover` queries `tailscale status --json`, lists online macOS, Linux, and Windows peers owned by your Tailscale user, and in an interactive terminal offers to add them to your fleet list:

```bash
aiup fleet discover                 # list your online tailnet computers (prompts to add in a terminal)
aiup fleet discover --add           # add discovered hosts without prompting
aiup fleet discover --all-owners    # include shared and tagged tailnet hosts
```

Without a terminal (and without `--add`), `aiup fleet discover` only prints the matching hostnames.

By default, discovery excludes shared nodes, peers owned by other users, and tagged devices. Pass `--all-owners` to include shared and tagged computers.

## Commands, live dashboard, and detached runs

```bash
aiup fleet [update|check|plan|doctor|attention|resume|retry|version]
aiup fleet status
aiup fleet tail HOST
```

`update` (the default) runs a plain `aiup` update on each targeted host, using that host's own preferences and settings. Use `--only HOST,...` or `--exclude HOST,...` to filter hosts. Global flags `--dry-run`, `--force`, `--show-unchanged`, `--verbose`, `--refresh`, `--no-sudo`, `--no-install`, `--timings`, and `--heartbeat-seconds N` pass through where applicable.

In an interactive terminal, `aiup fleet` opens a live Ratatui dashboard showing each host's state, current phase or tool, progress bar, elapsed time, and `Upd / Warn / Fail / Defer` counts. While remote hosts are still running, the local computer pauses its `transport-last` step (such as Tailscale) in a `Waiting` state so SSH connections stay up. Dashboard keys:

- `Up` / `Down`: select a host (or scroll when the log drawer is open)
- `Enter`: open or close the selected host's live log drawer
- `PageUp` / `PageDown` / `Home` / `End`: scroll or follow the log drawer
- `q` closes the dashboard. `Esc` closes the log drawer first, then the dashboard.

If a local run is active, aiup waits for it to finish. Detaching while remote runs are still unfinished returns exit code 1. Use `aiup fleet status` to check their progress.

Pass `--plain` (or run without a terminal) for line-by-line prefixed output instead of the dashboard.

## Machine-readable JSON output

Pass `--json` to emit structured JSON on stdout (progress and status notes stay off stdout):

```bash
aiup fleet check --json             # schema aiup-fleet-v1 (includes summary.drifted_hosts and summary.has_drift)
aiup fleet status --json            # schema aiup-fleet-status-v1
aiup fleet list --json              # schema aiup-fleet-list-v1
aiup fleet discover --json          # schema aiup-fleet-discover-v1
```

See [scripting.md](scripting.md#fleet-runs-aiup-fleet-v1) for the `aiup-fleet-v1` schema and field list.

Fleet streams line-delimited JSON (NDJSON) events (`--events-jsonl`). Each detached remote run has a persistent ID (`--run-id`). If SSH drops, fleet waits between reconnect attempts and calls `aiup attach RUN_ID --from-seq N --wait` to resume the stream. On Windows, aiup warns if the worker could not detach from the SSH job. In that case, disconnecting may stop the worker. Fleet schedules Tailscale updates last to reduce interruptions.

For a v1 update, fleet asks the host for `aiup history --latest` after a disconnect. If the host rejects the option or the old macOS CLI treats it as a tool name, fleet uses `aiup history` for the rest of that host's reconnect attempts. A timeout or SSH error leaves the option enabled. Fleet checks the log timestamp and follows the same log ID on later attempts. A v1 match is approximate because the remote command has no fleet run ID.

`aiup fleet status` reports on the last update run. If fleet can't attach, it labels the host's latest history separately from the saved fleet result. The latest log can belong to a different update. Read-only commands and dry runs save separate logs. `aiup fleet tail HOST` shows the last lines of the newest log for that host.

## Output safety and fleet logs

All remote output is stripped of terminal escape sequences, control characters, and bidi controls, redacted for URL credentials, `Authorization` headers, and common secret token shapes (`***`), and capped at 8 KiB per line.

Each host's cleaned output from the latest run is written to the `fleet/` directory (`~/.local/share/aiup/fleet` on macOS, `${XDG_STATE_HOME:-~/.local/state}/aiup/fleet` on Linux, `%LOCALAPPDATA%\aiup\state\fleet` on Windows). On macOS and Linux, the directory is mode `0700` and each log is mode `0600`. Each fleet log caps at 16 MiB, and a host run stops if it exceeds 64 MiB of captured output.

At the end of a run, fleet prints a summary per host, including elapsed time, counts, `reboot needed`, `sudo password needed`, and the path to the fleet log directory:

```text
Fleet summary: 3/4 finished successfully
  laptop  done  2:41  2 updated, 0 warnings, 0 failed, 0 deferred (this computer)
  desk    done  3:05  1 updated, 0 warnings, 0 failed, 0 deferred
  pi      done  0:48  0 updated, 0 warnings, 0 failed, 0 deferred
  server  could not connect over SSH  0:15  0 updated, 0 warnings, 0 failed, 0 deferred
Full output: ~/.local/share/aiup/fleet
```

Exit status is 0 when every computer finishes cleanly, 1 when any fails or cannot connect, 2 for invalid arguments, and 130 after Ctrl-C.

## System updates and privileges

System updates default to `auto` on each computer (`report` lists them; `ask` prompts in a terminal). For this computer, an interactive fleet run can authenticate `sudo` up front when needed (`--no-sudo` skips privileged steps). Remote SSH runs have no terminal and use `sudo -n`; work that needs a sudo password, interactive provenance approval, or elevation on Windows is deferred and noted in the summary. Run `aiup doctor --sudo-setup` to print a sudoers snippet, or run `aiup resume` directly in a terminal on the host.

When a host reports that a reboot is needed, the summary marks it `reboot needed` and leaves the restart to you. aiup never reboots computers or restarts services.
