# aiup fleet

Up: [docs](README.md). Related: [scripting](scripting.md), [install](install.md).

`aiup fleet` runs aiup on this computer and on every other computer you list, all at the same time. It works the same on macOS, Linux and Windows, and any computer can start it. Plain `aiup` on each computer still updates just that computer.

```bash
aiup fleet add desk laptop pi       # SSH hosts or aliases, saved on this computer only
aiup fleet                          # update this computer and the three others
aiup fleet check                    # what each one has waiting, changes nothing
aiup fleet --dry-run                # what each one would do
aiup fleet --system                 # update, then system packages, on each one
```

## How it reaches the other computers

aiup uses the `ssh` you already have. For each listed host it runs `ssh HOST aiup ...` in batch mode, so a host that would ask for a password or a new host key fails right away instead of waiting. Anything ssh can reach works: a LAN, a VPN, a tailnet or the internet. Your `~/.ssh/config` aliases, users, ports, keys and jump hosts all apply.

Fleet turns off agent forwarding, X11 forwarding, port forwarding and `LocalCommand` for its own connections, even when your ssh config turns them on, so a fleet host can't use your SSH agent or reach back into this computer. It doesn't share an open connection (`ControlMaster`), since a shared connection keeps the forwarding it was opened with. It asks for no terminal on the other end (`-T`), even when your ssh config asks for one, because with a terminal, aiup there would act as if someone could answer it and run plain `sudo`. It also sends a keepalive every 15 seconds and drops a host that misses three in a row.

Each remote computer needs:

- aiup installed, and on the PATH of a non-interactive SSH session. Check with `ssh HOST aiup version`. On Linux hosts whose SSH commands read no shell profile (Arch does this), install with `--system` so `/usr/local/bin/aiup` exists. See the [Linux](../linux/README.md) and [Windows](../windows/README.md) guides.
- Key-based SSH login that works without a prompt.

aiup never opens a port, runs a background service or stores credentials. It needs nothing beyond SSH.

## The fleet list

The list is a plain text file with one SSH host or alias per line. `#` starts a comment.

| System | File |
| --- | --- |
| macOS | `~/.local/share/aiup/fleet-hosts` |
| Linux | `${XDG_CONFIG_HOME:-~/.config}/aiup/fleet-hosts` |
| Windows | `%LOCALAPPDATA%\aiup\config\fleet-hosts` |

Set `AIUP_FLEET_FILE` to use another file. A host may contain only letters, digits and `. _ @ -`, and can't start with `-`, so an entry can never turn into an ssh option.

```bash
aiup fleet list                     # the list, with this computer marked
aiup fleet add HOST...              # add hosts
aiup fleet remove HOST...           # drop hosts
```

This computer always runs, locally, whether or not it's listed. If the list names this computer (by host name, its ssh `HostName`, or its Tailscale name), aiup runs it locally instead of over SSH. So you can copy the same list to every computer and start a fleet run from any of them.

## Finding computers with Tailscale

Tailscale is optional. When it's installed and running, `aiup fleet discover` lists your online Linux, macOS and Windows computers on the tailnet, asks each one for `aiup version` over SSH, and offers to add the ones that answer:

```text
$ aiup fleet discover
Asking 3 tailnet computers for `aiup version` over SSH...
  desk    windows  aiup 2026.11.10-01
  laptop  macOS    aiup 2026.11.10-01
  pi      linux    SSH works, no aiup
Add desk, laptop to the fleet list? [y/N]
```

`--add` adds them without asking. Without a terminal, discover only prints what it found. It reads the tailnet name from Tailscale and tries the short name first, then the full MagicDNS name. Without Tailscale, add hosts by name.

By default discover lists only computers owned by the same Tailscale user as this one. It leaves out computers shared with you from another tailnet, computers owned by other people on a shared tailnet, and computers with Tailscale tags, and it says how many it left out. A tagged computer has no person as its owner, so when this computer has tags, discover lists nothing without `--all-owners` and says why. `aiup fleet discover --all-owners` lists those too, with each one's owner login, so you can see whose computer you would be adding:

```text
$ aiup fleet discover --all-owners
Asking 2 tailnet computers for `aiup version` over SSH...
  desk  windows   me@example.com     aiup 2026.11.10-01
  nas   linux     other@example.com SSH works, no aiup
```

A computer counts as answering only when its reply looks like an aiup version. A reply that doesn't shows as "answered, no aiup version", and nothing from it is added. Each name still has to pass the same host check as the fleet list.

## What a run does

```bash
aiup fleet [update|check|plan|doctor|attention|resume|retry|version|system]
aiup fleet --system
```

`update` (the default) runs plain `aiup` everywhere. The other words run that aiup command everywhere. `--dry-run`, `--force`, `--show-unchanged`, `--verbose` and `--refresh` pass through. No other text you type is sent to a remote shell.

Every line of output starts with the computer's name. Terminal codes and control characters (C1 and bidi controls too) are taken out first, and each byte that isn't part of a UTF-8 character is shown as the replacement character `�` (U+FFFD), so a computer can't change your terminal or make a line read differently from what it holds. Secrets are hidden (see below), and then a line longer than 8 KiB is cut, so a cut never shows part of a secret. At the end a summary shows each computer's result and time:

```text
aiup fleet: 4 computers, 3 done, 1 not
  laptop  done                          2m41s (this computer)
  desk    done                          3m05s
  pi      done                            48s
  server  could not connect over SSH       15s
Full output for each computer: ~/.local/state/aiup/fleet
```

Each computer's full output from the newest run is saved in the fleet log folder: `~/.local/share/aiup/fleet` on macOS, `${XDG_STATE_HOME:-~/.local/state}/aiup/fleet` on Linux and `%LOCALAPPDATA%\aiup\state\fleet` on Windows. The logs hold the same cleaned lines you see. Both hide the user and password in a URL, `Authorization` values, and common token shapes (GitHub, GitLab, `sk-` API keys, npm, Slack and AWS access key IDs) as `***`. On macOS and Linux the folder is readable only by you (mode 700) and each log too (mode 600). A log stops at 16 MiB with one line that says so. Each log is named after its host, and a host whose name had to change to make a file name, such as `user@desk`, gets a short hash added so two hosts never share a log. A computer that writes more than 64 MiB in one step is stopped, and its summary row says "stopped: too much output". The limit counts each step on its own, so `aiup fleet --system` allows 64 MiB for the update and 64 MiB for `aiup system`, but a computer stopped during the update doesn't go on to `aiup system`. On Linux and Windows, fleet stops this computer's own run together with everything that run started. A Mac's run that is over the limit stops the next time it writes.

A fleet run has no terminal on the other end, so anything that needs one is put off, the same as any run without a terminal. That covers sudo password prompts, provenance questions and system package updates set to `ask`. The summary says "done, some deferred", and `aiup attention` on that computer shows what's left. `aiup fleet resume` retries it, or run `aiup resume` on that computer to answer the prompts. On Linux and Windows, `aiup settings system auto` on a computer lets plain runs there do system package updates without asking.

Exit status is 0 when every computer finished, 1 when any did not, 2 for a mistyped command and 130 after Ctrl-C.

Ctrl-C stops this computer's run and closes every SSH connection. Fleet runs remote commands without a terminal, so closing the connection does not reliably stop aiup on the other computer: it may keep going until it next writes output or until it's done. Check that computer with `aiup fleet attention` or with `aiup history` there.

## System packages

`aiup fleet system` runs `aiup system` on every computer: each Linux or Windows system package manager's full upgrade. `aiup fleet --system` runs a plain update and then `aiup system` on each computer, one after the other. `aiup system` still runs after an update that failed, but not on a computer that could not be reached or has no aiup. `--dry-run` and `--verbose` pass through to `aiup system`; no other flag does.

A fleet run has no terminal on the other end, so `aiup system` can't ask its usual question there. Typing `aiup fleet system` or `aiup fleet --system` is your answer, so fleet sends `aiup system --yes`. A computer with an aiup from before `--yes` refuses it and shows "aiup too old for fleet system". Update aiup on that computer, or run `aiup system` there. sudo runs as `sudo -n`, so it never prompts: a computer where sudo needs a password shows "deferred: sudo password", and what needed sudo is put off. Run `aiup system` in a terminal there for that part.

On Windows, an SSH login to an administrator account gets an elevated session, with no UAC prompt. So `aiup fleet system` on such a computer runs the winget and Chocolatey steps that need administrator rights right away. A standard account gets no elevation, and those steps are put off as in any run without a terminal.

Fleet never reboots or restarts anything. When `aiup system` on a computer prints a line that starts with `Reboot needed`, its summary row says "reboot needed" and you restart it when it suits you. macOS has no `aiup system`, so a Mac shows "done, no aiup system" for that part.

```text
aiup fleet: 4 computers, 3 done, 1 not
  laptop  done, no aiup system          2m41s (this computer)
  desk    done                          6m12s
  pi      done                          4m05s  reboot needed
  server  deferred: sudo password       1m20s
```
