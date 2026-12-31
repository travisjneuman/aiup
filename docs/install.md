# Install

aiup v2 is a single native Rust binary for macOS, Linux, and Windows. The interactive catalog and platform install targets are built in, and releases are published as Ed25519-signed archives on [GitHub Releases](https://github.com/travisjneuman/aiup/releases).

You do not need Bash, Python, or `fzf` to install or run aiup itself.

## Quick install

macOS:

```sh
curl -fsSL https://raw.githubusercontent.com/travisjneuman/aiup/main/macos/install-aiup | sh
export PATH="$HOME/.local/bin:$PATH"
```

Linux:

```sh
curl -fsSL https://raw.githubusercontent.com/travisjneuman/aiup/main/linux/install-aiup | sh
export PATH="$HOME/.local/bin:$PATH"
```

Windows PowerShell:

```powershell
irm https://raw.githubusercontent.com/travisjneuman/aiup/main/windows/install-aiup.ps1 | iex
```

Platform guides cover prerequisites, PATH, privileges, system updates, state locations, and uninstall steps:

- [Linux](../linux/README.md)
- [Windows](../windows/README.md)

The rest of this page covers macOS.

## Supported platforms

| Platform | Support baseline |
| --- | --- |
| macOS | macOS 14 Sonoma or newer on Apple Silicon (`aarch64`) and 64-bit Intel (`x86_64`) |
| Linux | glibc 2.31 or newer on `x86_64` and `aarch64` (musl is not supported by prebuilt releases) |
| Windows | 64-bit Windows (`x86_64`; Windows 11 ARM64 uses x64 emulation unless a native ARM64 archive is published) |

## What the macOS installer does

The installer needs `curl`, `tar`, `awk`, a SHA-256 tool (`shasum`, `sha256sum`, or `openssl`), and an Ed25519 verifier (OpenSSL 3 with `pkeyutl -rawin` or OpenSSH `ssh-keygen -Y verify`). Stock macOS includes `curl`, `tar`, `awk`, `shasum`, and OpenSSH `ssh-keygen`, so no Homebrew or Xcode Command Line Tools are needed to install aiup.

When you run the installer:

1. It downloads `release-v2.json` over HTTPS and resolves the release version to its immutable `/releases/download/v<version>/` URL.
2. It downloads `SHA256SUMS` and the matching signature from that versioned URL (`SHA256SUMS.sig` for OpenSSL 3, or `SHA256SUMS.sshsig` in the `aiup` namespace for `ssh-keygen -Y verify`) and verifies the Ed25519 signature against the pinned public key. Older releases published before `SHA256SUMS.sshsig` require OpenSSL 3 to verify `SHA256SUMS.sig`.
3. It checks the SHA-256 of `release-v2.json` and the matching macOS archive (`aiup-aarch64-apple-darwin.tar.gz` or `aiup-x86_64-apple-darwin.tar.gz`) against the signed `SHA256SUMS`.
4. It verifies that the archive contains only a single safe `aiup` entry, extracts it to a bounded staging file beside the destination, and runs `aiup version` on the staged binary to confirm it runs and matches the signed version before replacing `~/.local/bin/aiup`.
5. It refuses to run as root unless `AIUP_ALLOW_ROOT=1` is set, and refuses to overwrite an unrecognized non-aiup file or symbolic link at the destination.
6. It runs `aiup setup-path` (unless `AIUP_NO_MODIFY_PATH=1`) to add a marked `# >>> aiup PATH >>>` block to your shell startup files.

Environment variables:

| Variable | What it does |
| --- | --- |
| `AIUP_LOCAL_BIN=/path/to/bin` | Install `aiup` into this directory instead of `~/.local/bin`. |
| `AIUP_NO_MODIFY_PATH=1` | Leave shell startup files unchanged. |
| `AIUP_ALLOW_ROOT=1` | Allow installing as root (for containers or system directories). |
| `AIUP_RELEASE_BASE=https://...` | Override the HTTPS release download base URL. |

## Manual install

Download `release-v2.json`, `SHA256SUMS`, `SHA256SUMS.sig` (or `SHA256SUMS.sshsig`), and the archive for your OS and CPU from [GitHub Releases](https://github.com/travisjneuman/aiup/releases). Verify the signature and checksum, extract the `aiup` binary into a directory on your PATH, and run `aiup version`.

## First run

```sh
aiup version
aiup check
aiup list
```

Everyday commands:

```sh
aiup              # update macOS software and installed catalog tools
aiup list         # browse, install, or remove tools in the built-in catalog
aiup only grok    # install or update one selected tool
aiup doctor       # show PATH conflicts and setup warnings
aiup self-update  # install the latest signed aiup release
```

Homebrew does not need to be installed beforehand. When a selected macOS action needs Homebrew, aiup runs Homebrew's official installer interactively in a terminal so it can ask for confirmation and administrator access. A supported Homebrew setup requires current Xcode Command Line Tools (`xcode-select --install` if `xcode-select -p` fails).

Normal package updates run unattended. A Homebrew tap already installed on the Mac is trusted automatically; a missing tap required by a selected tool asks before it is added. Explicit uninstall, app-adoption, and npm provenance-loss prompts also require confirmation. In an interactive update run, aiup asks for `sudo` up front when needed; pass `--no-sudo` to skip privileged steps. Remote and non-interactive runs use `sudo -n`.

## npm command setup and recovery

When aiup installs or updates a tool through its npm provider, it checks that the package is in its own npm directory (`AIUP_NPM_PREFIX` if set).

- On **macOS and Linux**, aiup checks that each npm command resolves to the executable declared inside the package. It links the command into `~/.local/bin` (or `AIUP_LOCAL_BIN`) without overwriting existing files or links. If an update drops a command or you remove the package through aiup, it removes only links it recorded and can still identify as its own.
- On **Windows**, aiup appends the npm directory to your user PATH if missing. It leaves existing entries in order and keeps the directory on PATH when you remove a tool.

Restart your terminal. An older copy earlier on PATH can still win. Use `type -a COMMAND` in Bash or Zsh, or `Get-Command COMMAND -All` in PowerShell, to see which copy runs. `aiup duplicates` can show two copies even when both came from npm. `aiup doctor --fix` prints suggested steps. aiup leaves outside copies in place.

If the result says `Could not finish npm command setup`, the package may already be installed. Read `aiup history --latest TOOL` and `aiup logs TOOL`. Resolve any name conflict with the manager that owns the older copy, or adjust PATH to select the copy you want. Make sure your local bin directory is on PATH on macOS and Linux. To retry npm setup even when the installed version is current, run `aiup --force only TOOL`. This runs the updater again. Restart your terminal afterward.

## Updates, offline use, and state (macOS)

Run `aiup self-update --check` to see whether a newer signed release is available, or `aiup self-update` to install it. Self-update verifies the Ed25519 signature on `SHA256SUMS`, checks `release-v2.json` and the archive SHA-256, extracts with size limits, and atomically replaces the installed binary.

You can open `aiup list`, `aiup version`, `aiup history`, and `aiup logs` offline. Version checks, release notes, and package managers use the network when needed.

On macOS, aiup stores its preferences, logs, fleet data, and caches under `~/.local/share/aiup` (or `AIUP_STATE_DIR` when set). See [privacy.md](privacy.md) for what each file holds.

## Migrating from aiup v1

Running the v2 installer automatically replaces an existing v1 `~/.local/bin/aiup` launcher with the native binary. The old v1 `--system` and `--uninstall` installer flags were removed in v2. If you previously installed a shared v1 shim in `/usr/local/bin/aiup`, the installer warns you and prints the cleanup command.

Old v1 runtime generations in `~/.local/share/aiup/generations` are no longer used by v2 and can be removed whenever you like.

## Uninstall (macOS)

If you want aiup to clean up managed npm links, run `aiup remove TOOL` for those packages first. These steps remove the aiup binary and shell setup while leaving installed tools in place.

```sh
rm -f "${AIUP_LOCAL_BIN:-$HOME/.local/bin}/aiup"
for profile in ~/.zshrc ~/.zprofile ~/.zshenv ~/.bashrc ~/.profile; do
  [ -f "$profile" ] || continue
  sed -i '' '/# >>> aiup PATH >>>/,/# <<< aiup PATH <<</d' "$profile"
done
rm -f ~/.config/fish/conf.d/aiup.fish
```

The following optional step also deletes the default managed npm directory and link records along with preferences, history, logs, and caches. Skip it if you still use those packages. Any remaining links into that directory will stop working.

```sh
rm -rf ~/.local/share/aiup
```
