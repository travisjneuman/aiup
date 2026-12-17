# Linux | aiup

aiup on Linux is a single native Rust binary built for `x86_64` and `aarch64` (glibc 2.31 or newer). It reads the same built-in catalog as macOS, with Linux install targets from `catalog/platforms.tsv`. `aiup help` lists all commands.

You do not need Python or `fzf` to install or run aiup.

## What you need

- Linux on `x86_64` or `aarch64` with glibc 2.31 or newer (Ubuntu 20.04+, Debian 11+, Arch, Fedora, openSUSE, and similar distros). Prebuilt releases do not support musl libc (such as Alpine).
- `curl`, `tar`, `awk`, a SHA-256 tool (`sha256sum`, `shasum`, or `openssl`), and an Ed25519 verifier (OpenSSL 3 with `pkeyutl -rawin` or OpenSSH `ssh-keygen -Y verify`).
- HTTPS access to [GitHub Releases](https://github.com/travisjneuman/aiup/releases).

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/travisjneuman/aiup/main/linux/install-aiup | sh
export PATH="$HOME/.local/bin:$PATH"
```

The installer:

1. Checks the OS, CPU architecture, and glibc floor (2.31+), and refuses to run as root unless `AIUP_ALLOW_ROOT=1` is set.
2. Fetches `release-v2.json` over HTTPS and pins all downloads to that release's immutable `/releases/download/v<version>/` URL.
3. Downloads `SHA256SUMS` and the matching signature (`SHA256SUMS.sig` for OpenSSL 3, or `SHA256SUMS.sshsig` in the `aiup` namespace for `ssh-keygen -Y verify`) and verifies the Ed25519 signature against the pinned public key. Older releases published before `SHA256SUMS.sshsig` require OpenSSL 3 to verify `SHA256SUMS.sig`.
4. Verifies the SHA-256 of `release-v2.json` and the matching Linux archive (`aiup-x86_64-unknown-linux-gnu.tar.gz` or `aiup-aarch64-unknown-linux-gnu.tar.gz`) against the signed `SHA256SUMS`.
5. Checks that the archive holds only one safe `aiup` entry, extracts it within a 64 MiB limit to a staging file beside the destination, and runs `aiup version` on the staged binary before replacing `~/.local/bin/aiup`.
6. Refuses to overwrite an unrecognized non-aiup file or symbolic link at the destination, cleans up a verified retired v1 user launcher if present, and runs `aiup setup-path` unless `AIUP_NO_MODIFY_PATH=1`.

Environment variables:

| Variable | What it does |
| --- | --- |
| `AIUP_LOCAL_BIN=/path/to/bin` | Install `aiup` into this directory instead of `~/.local/bin`. |
| `AIUP_NO_MODIFY_PATH=1` | Leave shell startup files unchanged. |
| `AIUP_ALLOW_ROOT=1` | Allow installing and running as root (for containers or `/usr/local/bin` installs). |
| `AIUP_RELEASE_BASE=https://...` | Override the HTTPS release download base URL. |

## PATH and one-off SSH commands

Unless `AIUP_NO_MODIFY_PATH=1` is set, the installer runs `aiup setup-path` to add one marked block (`# >>> aiup PATH >>>` to `# <<< aiup PATH <<<`) to your shell startup files. Running it again does not duplicate the block. New shells pick up the change; in the shell you installed from, run `export PATH="$HOME/.local/bin:$PATH"`.

Some distros build bash so that a non-interactive SSH command such as `ssh host aiup check` (used by `aiup fleet`) reads no user startup file, leaving `~/.local/bin` off PATH. On those hosts, install the native binary into `/usr/local/bin`:

```sh
sudo env AIUP_ALLOW_ROOT=1 AIUP_LOCAL_BIN=/usr/local/bin AIUP_NO_MODIFY_PATH=1 \
  sh -c 'curl -fsSL https://raw.githubusercontent.com/travisjneuman/aiup/main/linux/install-aiup | sh'
```

aiup still runs as whoever invokes it, with that user's own XDG state.

## Migrating from aiup v1

The v1 installer flags `--system` and `--uninstall` were removed in v2. Running the v2 installer automatically replaces an existing v1 `~/.local/bin/aiup` shim and removes the retired v1 `~/.local/share/aiup/launcher/aiup_launcher.py` file if verified.

If you previously installed a v1 shared shim with `--system` at `/usr/local/bin/aiup`, it can shadow `~/.local/bin/aiup` (especially over SSH). The installer detects it and prints the cleanup command:

```sh
sudo rm -f /usr/local/bin/aiup /usr/local/lib/aiup/aiup_launcher.py
sudo rmdir /usr/local/lib/aiup 2>/dev/null || true
```

## Uninstall

Remove the binary and any marked `# >>> aiup PATH >>>` blocks from your shell startup files:

```sh
rm -f "${AIUP_LOCAL_BIN:-$HOME/.local/bin}/aiup"
for profile in ~/.profile ~/.bash_profile ~/.bash_login ~/.bashrc ~/.zshenv ~/.zshrc ~/.zprofile; do
  [ -f "$profile" ] || continue
  sed -i '/# >>> aiup PATH >>>/,/# <<< aiup PATH <<</d' "$profile"
done
rm -f ~/.config/fish/conf.d/aiup.fish
```

If you installed into `/usr/local/bin`, remove `/usr/local/bin/aiup` with `sudo rm -f /usr/local/bin/aiup`.

Your settings, history, and caches stay in place unless you remove them yourself:

```sh
rm -rf "${XDG_CONFIG_HOME:-$HOME/.config}/aiup" \
  "${XDG_DATA_HOME:-$HOME/.local/share}/aiup" \
  "${XDG_STATE_HOME:-$HOME/.local/state}/aiup" \
  "${XDG_CACHE_HOME:-$HOME/.cache}/aiup"
```

Uninstalling aiup does not uninstall any tools aiup installed.

## System updates

A plain `aiup` runs full upgrades for the system managers available on this computer, then updates installed catalog tools and enabled package lanes. The system pass covers apt, dnf, zypper, pacman and its AUR helper when present, Flatpak, and Snap. With apt, aiup refreshes package lists and runs `apt-get upgrade --with-new-pkgs`. Catalog tools covered by a full upgrade are rechecked afterward. A named pacman update is deferred to a full run.

On Omarchy, a pacman hook refuses a direct `pacman -Syu`, so the system pass runs `omarchy update -y` instead of pacman or the AUR helper. It updates the official repositories and AUR packages in one pass. Omarchy's reboot offer needs a terminal, so a run without one never reboots. Without a terminal, orphaned packages are listed and never removed.

`aiup check` and `aiup plan` list pending system updates. Use `aiup system [--yes]` to run just the system pass. Firmware has its own lane, `aiup settings extras fwupd auto|report|off`, which defaults to `auto` and follows the system privilege setting. After an upgrade, aiup reports whether a reboot is needed, lists services to restart when that data is available, and reports firmware waiting to apply at next boot. aiup leaves restarts to you.

## Privileges

aiup runs as you. System package managers and fwupd can use `sudo`, as can an approved recipe that requests it. In an interactive run, aiup asks for `sudo` up front when needed and keeps the session active while it works. Pass `--no-sudo` to skip privileged steps. A user-level package manager that asks for `sudo` is refused.

The system pass follows `aiup settings system` (default `auto`). Use `report` to list pending updates or `ask` for one prompt in a terminal. Without a terminal, `sudo` runs as `sudo -n`. Run `aiup doctor --sudo-setup` to print a sudoers snippet for unattended system updates.

The default AUR setting, `trust`, lets the helper update installed AUR packages without prompting. Use `aiup settings aur review` to see the build script and confirm first. Without a terminal, plain `aiup` and `aiup system` still upgrade the official repositories while AUR review waits.

## Where state lives

| What | Where |
| --- | --- |
| Settings (`preferences.json`, `channels.tsv`, `recipes.conf`, `fleet-hosts`) | `${XDG_CONFIG_HOME:-~/.config}/aiup` |
| Data and npm prefix | `${XDG_DATA_HOME:-~/.local/share}/aiup` |
| Logs, fleet state, and run history | `${XDG_STATE_HOME:-~/.local/state}/aiup` |
| Caches, HTTP ETags, and release notes | `${XDG_CACHE_HOME:-~/.cache}/aiup` |
| Runtime files | `$XDG_RUNTIME_DIR/aiup` when owned by you with mode 700, otherwise `${XDG_CACHE_HOME:-~/.cache}/aiup/run` |

`AIUP_STATE_DIR=/some/dir` puts all of them under that folder instead (`config`, `data`, `state`, `cache`, `run`). Non-absolute XDG values are ignored. aiup creates its state folders with mode 700 and refuses state paths that are symlinks. See [docs/privacy.md](../docs/privacy.md) for what each file holds.

## How aiup updates itself

Run `aiup self-update --check` to check for a newer signed release, or `aiup self-update` to install it. Self-update verifies the Ed25519 signature on `SHA256SUMS`, checks `release-v2.json` and the Linux archive SHA-256, extracts the binary with size limits, and atomically replaces the running executable.

You can open the built-in catalog offline. Package managers and version checks use the network as needed.
