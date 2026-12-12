"""Vendor self-updaters (channel ``vendor``, design doc sections 6.3 and 6.6).

Port of the macOS ``update_claude`` pattern: run the tool's own updater
(``claude update``), and when that fails, run the official install script
(``on_fail="next"``). Catalog cells look like ``script:URL;vendor:CMD``; the
loader turns them into ``Target(channel="vendor", update_command=CMD,
install_script=URL)``.

Latest versions come from the same release sources macOS ``live_source_spec``
uses (Claude's release channel, Grok's channel, Amp and Droid version files,
the Cursor installer, npm and PyPI), plus Tailscale's package index. A tool
with no known source reports its latest as unverified.

This module also finds the old versions some installers keep beside the
active one (Claude Code and Cursor Agent ``versions`` folders, Antigravity
``agy.*.old``) and describes a cleanup action for them, as macOS
``old_tool_versions`` does. Copies in use, the active copy, and anything
changed in the last 30 minutes are kept.

Some installers put their command in a home folder of their own that a
non-login shell (SSH) may not have on PATH. ``_COMMAND_HOMES`` lists those
folders per command, so version reads and post-install checks still find
the copy. ``after_change`` then notes when the new copy is not on PATH or
when another copy (a mise or asdf shim, an npm shim) runs first.

On Windows a copy under Program Files is a machine install (Tailscale's):
its updater runs only in an elevated session, and aiup never removes or
moves it. ``_PROGRAM_FILES_HOMES`` names the folders searched when PATH
lacks them.
"""

from __future__ import annotations

import os
import re
import time
from dataclasses import replace
from pathlib import Path
from typing import TYPE_CHECKING, Dict, List, Mapping, NamedTuple, Optional, Sequence, Set, Tuple

from aiup.engine.cache import read_json
from aiup.engine.net import clean_version
from aiup.model import Action, Installed, Latest, Ownership, Step, Target
from aiup.providers.base import Provider
from aiup.providers.script import (
    ALL_OSES, STEP_IDLE_TIMEOUT, STEP_TIMEOUT, aiup_config, batch_args_safe, catalog_entry, empty_action, env_dir,
    env_of, fetch_text, find_command, first_line, home, installed_by_commands, is_windows, local_bin, numeric_part,
    os_name, path_inside, path_setup_step, python_executable, read_command, real_path, remove_file_step,
    script_refused_note, script_step, which,
)

if TYPE_CHECKING:
    from aiup.engine.context import Context

# Installer URL prefix -> the command it installs (macOS *_INSTALL_URL values).
_SCRIPT_COMMANDS: Tuple[Tuple[str, str], ...] = (
    ("https://claude.ai/install.", "claude"),
    ("https://cursor.com/install", "cursor-agent"),
    ("https://antigravity.google/cli/install", "agy"),
    ("https://x.ai/cli/install", "grok"),
    ("https://aider.chat/install", "aider"),
    ("https://ampcode.com/install", "amp"),
    ("https://app.factory.ai/cli", "droid"),
    ("https://opencode.ai/", "opencode"),
    ("https://hermes-agent.nousresearch.com/install", "hermes"),
    ("https://code.kimi.com/kimi-code/install", "kimi"),
)


class _Source(NamedTuple):
    kind: str          # claude | grok | text | regex | npm | pypi
    arg: str = ""      # URL or package
    pattern: str = ""  # regex kind
    main: bool = False  # compare only the leading numbers


# Command -> release source (macOS live_source_spec).
_SOURCES: Dict[str, _Source] = {
    "claude": _Source("claude"),
    "grok": _Source("grok"),
    "amp": _Source("text", "https://static.ampcode.com/cli/cli-version.txt", main=True),
    "droid": _Source("text", "https://downloads.factory.ai/factory-cli/LATEST"),
    "cursor-agent": _Source("regex", "https://cursor.com/install", r"downloads\.cursor\.com/lab/([^/]+)/", main=True),
    "opencode": _Source("npm", "@opencode/cli"),
    "aider": _Source("pypi", "aider-chat"),
    "tailscale": _Source("regex", "https://pkgs.tailscale.com/stable/?mode=json", r'"MSIsVersion"\s*:\s*"([^"]+)"'),
}

# Commands that update themselves once installed (macOS update_antigravity).
_SELF_UPDATING: Dict[str, str] = {
    "agy": "Antigravity CLI updates itself in the background.",
}

# Tighter non-interactive idle timeouts (seconds) for fast CLI self-updaters that
# can hang after updating (for example, hermes update waiting on a Windows
# dashboard restart). Interactive terminal runs drop idle_timeout in engine.execute.
_UPDATER_IDLE_TIMEOUTS: Mapping[str, float] = {
    "hermes": 180.0,
}

_GROK_CHANNEL = re.compile(r"^[a-z0-9_-]{1,32}$")
_CLAUDE_CHANNELS = ("latest", "stable")
_SETTINGS_MAX_BYTES = 1024 * 1024
_SCRIPT_MAX_BYTES = 4 * 1024 * 1024
_RECENT_SECONDS = 30 * 60
_MAPS_MAX_BYTES = 1024 * 1024

# Deletes each argument. On Windows the path is renamed first: a file or
# folder in use cannot be renamed, so it is kept. Never fails the run.
_DELETE_CODE = (
    "import os, shutil, sys\n"
    "for p in sys.argv[1:]:\n"
    "    try:\n"
    "        if os.name == 'nt':\n"
    "            q = p + '.aiup-delete'\n"
    "            os.replace(p, q)\n"
    "            p = q\n"
    "        if os.path.isdir(p) and not os.path.islink(p):\n"
    "            shutil.rmtree(p)\n"
    "        else:\n"
    "            os.remove(p)\n"
    "        print('removed ' + p)\n"
    "    except OSError as e:\n"
    "        print('kept ' + p + ': ' + str(e.strerror or e))\n"
)


# ----- commands and folders -----------------------------------------------------


def command_of(target: Target) -> str:
    """The command a vendor or script target manages, or ""."""
    if target.update_command:
        words = target.update_command.split()
        return words[0] if words else ""
    url = target.install_script or (target.package if target.channel == "script" else "")
    for prefix, command in _SCRIPT_COMMANDS:
        if url.startswith(prefix):
            return command
    return ""


def known_commands(ctx: "Context", target: Target) -> Tuple[str, ...]:
    """Commands to look for when reading the installed version.

    The installers aiup knows come first, then the catalog entry's commands,
    so a script tool missing from ``_SCRIPT_COMMANDS`` is still found.
    """
    names: List[str] = []
    command = command_of(target)
    if command:
        names.append(command)
    for name in _catalog_commands(ctx, target):
        if name and name not in names:
            names.append(name)
    return tuple(names)


def _catalog_commands(ctx: "Context", target: Target) -> Tuple[str, ...]:
    entry = catalog_entry(ctx, target)
    return tuple(entry.commands) if entry is not None else ()


# Folders other managers own. A command found there is the distro's, Nix's,
# Snap's, Flatpak's, Homebrew's or a Windows manager's copy, never one a
# vendor installer put in place, so aiup does not run its updater or count it.
_SYSTEM_ROOTS = ("/usr/bin", "/usr/sbin", "/bin", "/sbin", "/usr/lib", "/usr/libexec", "/usr/share",
                 "/nix/store", "/snap", "/var/lib/snapd", "/var/lib/flatpak")
_MANAGED_PARTS = ("/flatpak/exports/", "/cellar/", "/windowsapps/", "/scoop/", "/chocolatey/", "/winget/",
                  "/pipx/venvs/")


def python_env_script(path: str) -> bool:
    """True for a console script pip put in a Python install or virtual environment.

    That is ``Scripts`` beside ``python.exe`` or ``pyvenv.cfg`` (Windows), or a venv
    ``bin`` beside ``pyvenv.cfg``. Its own updater refuses (``yt-dlp -U`` says to use
    pip), so it is never the vendor copy. Only the path found on PATH counts: a
    ``~/.local/bin`` link into a venv is how some vendor installers publish their tool.
    """
    folder = Path(path).parent
    root = folder.parent
    name = folder.name.lower()
    if name == "scripts":
        return (root / "python.exe").is_file() or (root / "pyvenv.cfg").is_file()
    return name == "bin" and (root / "pyvenv.cfg").is_file()


# Script installers whose official install script delegates to ``uv tool install``
# (fallback when ``ctx.catalog`` is not attached to a synthetic context).
_UV_SCRIPT_COMMANDS = frozenset({"aider", "vibe", "ramalama", "hf", "dcode"})


def _script_allows_uv(ctx: "Context", target: Target) -> bool:
    """True when a ``script`` target belongs to a tool whose installer may use ``uv tool``."""
    if target.channel != "script":
        return False
    entry = catalog_entry(ctx, target)
    if entry is not None:
        return any(t.channel == "uv" for t in entry.targets_for(os_name(ctx)))
    return command_of(target) in _UV_SCRIPT_COMMANDS


def vendor_copy(ctx: "Context", path: str, allow_uv: bool = False) -> bool:
    """False when ``path`` is missing or (directly or via symlink) belongs to another manager.

    Other managers here include ``uv`` tools (unless ``allow_uv`` is True for a
    uv-backed ``script`` installer such as ``aider``), ``pipx``, npm (its global
    ``bin`` links into ``lib/node_modules``, and on Windows its shim folders),
    version managers (mise and asdf shims/installs, never removed by aiup), and
    pnpm global packages (pnpm's own shims for them, see ``_pnpm_package``).
    """
    if not path or not os.path.isfile(path):
        return False
    if python_env_script(path):
        return False
    if version_manager_of(path) or _mise_owned(ctx, path) or (not allow_uv and _uv_owned(ctx, path)):
        return False
    if _npm_owned(ctx, path) or _pnpm_package(ctx, path):
        return False
    for candidate in (path, real_path(path)):
        if not is_windows(ctx) and any(path_inside(candidate, root) for root in _SYSTEM_ROOTS):
            return False
        lowered = _slashed(candidate)
        if any(part in lowered for part in _MANAGED_PARTS):
            return False
    return True


def _mise_owned(ctx: "Context", path: str) -> bool:
    """True when ``path`` (or its symlink target) lives under mise's data folder."""
    if version_manager_of(path) == "mise":
        return True
    env = env_of(ctx)
    roots: List[str] = []
    for var in ("MISE_DATA_DIR", "MISE_INSTALLS_DIR"):
        value = env.get(var, "")
        if value and os.path.isabs(value):
            roots.append(value)
    if is_windows(ctx):
        from aiup.paths import local_appdata

        roots.append(str(local_appdata(env) / "mise"))
    else:
        roots.append(str(env_dir(ctx, "XDG_DATA_HOME", home(ctx) / ".local" / "share") / "mise"))
    for candidate in (path, real_path(path)):
        if any(path_inside(candidate, root) for root in roots):
            return True
    return False


def _uv_owned(ctx: "Context", path: str) -> bool:
    """True when ``path`` (or its symlink target) belongs to a ``uv tool`` installation."""
    for candidate in (path, real_path(path)):
        if "/uv/tools/" in _slashed(candidate):
            return True
    from aiup.providers import uv as uv_mod

    root = uv_mod.tool_dir(ctx)
    resolved = real_path(path)
    if path_inside(resolved, real_path(str(root))):
        return True
    if path_inside(path, str(uv_mod.bin_dir(ctx))) and root.is_dir():
        wanted = os.path.normcase(os.path.normpath(path))
        try:
            entries = sorted(root.iterdir())
        except OSError:
            return False
        for env_folder in entries:
            if any(os.path.normcase(os.path.normpath(p)) == wanted for p in uv_mod.receipt_paths(env_folder)):
                return True
    return False


def _slashed(path: str) -> str:
    return path.replace("\\", "/").lower()


# Version managers whose shims and installs put another copy first on PATH.
_VERSION_MANAGERS: Tuple[Tuple[str, str], ...] = (
    ("/mise/shims/", "mise"), ("/mise/installs/", "mise"),
    ("/.asdf/shims/", "asdf"), ("/.asdf/installs/", "asdf"),
)


def version_manager_of(path: str) -> str:
    """``mise`` or ``asdf`` when ``path`` (or its target) is that manager's copy, else ""."""
    for candidate in (path, real_path(path)):
        lowered = _slashed(candidate)
        for part, name in _VERSION_MANAGERS:
            if part in lowered:
                return name
    return ""


def _npm_owned(ctx: "Context", path: str) -> bool:
    """True for npm's global shims and package files (never an install-script copy).

    On Linux and macOS a global npm command is ``<prefix>/bin/x`` linking into
    ``<prefix>/lib/node_modules``; only that exact layout counts, so an
    installer that keeps node_modules in a folder of its own is not caught.
    The prefix folder alone never counts there: with ``NPM_CONFIG_PREFIX=~/.local``
    the vendor installers' commands share ``~/.local/bin`` with npm's links.
    On Windows npm's shims sit in ``%APPDATA%\\npm`` or the configured prefix,
    which npm uses for nothing else.
    """
    if "/npm/node_modules/" in _slashed(path):
        return True
    if not is_windows(ctx):
        prefix = os.path.dirname(os.path.dirname(path))
        return bool(prefix) and path_inside(real_path(path), os.path.join(real_path(prefix), "lib", "node_modules"))
    from aiup.paths import roaming_appdata

    env = env_of(ctx)
    prefixes: List[str] = [str(roaming_appdata(env) / "npm")]
    for name in ("npm_config_prefix", "NPM_CONFIG_PREFIX"):
        value = env.get(name, "")
        if value and os.path.isabs(value):
            prefixes.append(value)
    return any(path_inside(path, prefix) for prefix in prefixes)


# ----- commands with a home folder of their own ---------------------------------

# Command -> (variable that names its home, default homes per OS). A default
# is (root, relative path); roots: "data" is $XDG_DATA_HOME or ~/.local/share,
# "home" is the home folder, "local" is %LOCALAPPDATA%. When the variable is
# set only its folder counts. Each home is searched as is and with "bin"
# added (pnpm 11 moved its commands to $PNPM_HOME/bin).
_COMMAND_HOMES: Mapping[str, Tuple[str, Mapping[str, Tuple[Tuple[str, str], ...]]]] = {
    "pnpm": ("PNPM_HOME", {
        "linux": (("data", "pnpm"), ("home", ".local/share/pnpm")),
        "darwin": (("home", "Library/pnpm"),),
        "windows": (("local", "pnpm"),),
    }),
}

# The commands a home's own installer puts there. Only these may be removed
# from it: the rest of the folder holds pnpm's store and global packages.
_HOME_SHIMS: Mapping[str, Tuple[str, ...]] = {
    "pnpm": ("pnpm", "pn", "pnpx", "pnx"),
}
_WINDOWS_SHIM_SUFFIXES = ("", ".exe", ".cmd", ".ps1")


def _home_owner(command: str) -> str:
    """The ``_COMMAND_HOMES`` key whose home holds ``command`` (pnpx -> pnpm), or ""."""
    name = command.lower()
    for stem in (".exe", ".cmd", ".ps1", ".bat"):
        if name.endswith(stem):
            name = name[: -len(stem)]
            break
    if name in _COMMAND_HOMES:
        return name
    for owner, shims in _HOME_SHIMS.items():
        if name in shims:
            return owner
    return ""


def command_homes(ctx: "Context", command: str) -> Tuple[Path, ...]:
    """The home folders listed for ``command`` (or the tool whose shim it is)."""
    owner = _home_owner(command)
    if not owner:
        return ()
    variable, defaults = _COMMAND_HOMES[owner]
    value = env_of(ctx).get(variable, "")
    if value and os.path.isabs(value):
        return (Path(value),)
    found: List[Path] = []
    for root, rel in defaults.get(os_name(ctx), ()):
        base = _home_root(ctx, root)
        if base is not None and base / rel not in found:
            found.append(base / rel)
    return tuple(found)


def _home_root(ctx: "Context", root: str) -> Optional[Path]:
    if root == "home":
        return home(ctx)
    if root == "data":
        return env_dir(ctx, "XDG_DATA_HOME", home(ctx) / ".local" / "share")
    if root == "local":
        from aiup.paths import local_appdata

        return local_appdata(env_of(ctx))
    return None


def command_dirs(ctx: "Context", commands: Sequence[str]) -> Tuple[str, ...]:
    """Extra folders to search for ``commands``: each home and its ``bin``."""
    dirs: List[str] = []
    for command in commands:
        for folder in command_homes(ctx, command):
            for candidate in (folder, folder / "bin"):
                if str(candidate) not in dirs:
                    dirs.append(str(candidate))
    return tuple(dirs)


# A pnpm shim script names the package it runs: a path through pnpm's global
# folder (``global/5/node_modules/...``) or its ``.pnpm`` store links.
_PNPM_SHIM_TARGET = re.compile(r"[/\\]\.pnpm[/\\]|[/\\]global[/\\][^/\\\s\"']+[/\\]node_modules[/\\]")
_SHIM_MAX_BYTES = 64 * 1024


def _pnpm_package(ctx: "Context", path: str) -> bool:
    """True for a pnpm global package's command: a shim pnpm wrote, wherever it sits.

    pnpm's own commands (pnpm, pnpx ...) never count. A link counts when its
    target is under a pnpm home's ``global`` folder or a ``.pnpm`` folder; a
    file counts when it is a small shim script whose text points there. The
    folder alone never counts: ``PNPM_HOME=~/.local/bin`` puts pnpm's shims
    beside the vendor installers' commands.
    """
    if _home_owner(os.path.basename(path)) == "pnpm":
        return False
    if os.path.islink(path):
        target = real_path(path)
        if "/.pnpm/" in _slashed(target):
            return True
        return any(path_inside(target, str(folder / "global")) for folder in command_homes(ctx, "pnpm"))
    return _pnpm_shim_text(path)


def _pnpm_shim_text(path: str) -> bool:
    """True when ``path`` is a small script whose text runs a pnpm global package."""
    try:
        if os.path.getsize(path) > _SHIM_MAX_BYTES:
            return False   # a real program, never a shim
        with open(path, "rb") as handle:
            text = handle.read(_SHIM_MAX_BYTES).decode("utf-8", "replace")
    except OSError:
        return False
    return bool(_PNPM_SHIM_TARGET.search(text))


# ----- machine installs under Program Files (Windows) ---------------------------

# Command -> its folder under Program Files. Searched after PATH and the
# vendor folders; a copy there is never removed (``remove_command_action``
# removes only from ``vendor_dirs``) and never added to PATH.
_PROGRAM_FILES_HOMES: Mapping[str, str] = {
    "tailscale": "Tailscale",
}


def _program_files_roots(ctx: "Context") -> Tuple[str, ...]:
    env = env_of(ctx)
    roots: List[str] = []
    for name in ("ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"):
        value = env.get(name, "")
        if value and os.path.isabs(value) and value not in roots:
            roots.append(value)
    return tuple(roots) or (r"C:\Program Files",)


def program_files_dirs(ctx: "Context", commands: Sequence[str]) -> Tuple[str, ...]:
    """The Program Files folders listed for ``commands`` on Windows, else ()."""
    if not is_windows(ctx):
        return ()
    dirs: List[str] = []
    for command in commands:
        folder = _PROGRAM_FILES_HOMES.get(command, "")
        if folder:
            for root in _program_files_roots(ctx):
                candidate = os.path.join(root, folder)
                if candidate not in dirs:
                    dirs.append(candidate)
    return tuple(dirs)


def machine_copy(ctx: "Context", path: str) -> bool:
    """True for a Windows copy under Program Files: installed for every user, updated elevated."""
    return is_windows(ctx) and bool(path) and any(path_inside(path, root) for root in _program_files_roots(ctx))


def find_vendor_command(ctx: "Context", command: str, allow_uv: bool = False) -> Optional[str]:
    """``command`` on PATH or in the vendor folders, skipping other managers' copies."""
    if not command:
        return None
    dirs = vendor_dirs(ctx) + command_dirs(ctx, (command,)) + program_files_dirs(ctx, (command,))
    return find_command(ctx, command, dirs, lambda path: vendor_copy(ctx, path, allow_uv=allow_uv))


def vendor_dirs(ctx: "Context") -> Tuple[str, ...]:
    """Folders vendor installers put commands in, searched after PATH."""
    dirs: List[Path] = [local_bin(ctx), home(ctx) / ".opencode" / "bin"]
    if is_windows(ctx):
        from aiup.paths import local_appdata

        dirs.append(local_appdata(env_of(ctx)) / "agy" / "bin")
    return tuple(str(d) for d in dirs)


# ----- release sources ----------------------------------------------------------


def release_latest(ctx: "Context", target: Target, timeout: float) -> Latest:
    """The newest release of a vendor tool from its official source."""
    command = command_of(target)
    source = _SOURCES.get(command)
    if source is None:
        return Latest("", "vendor-endpoint", "no release source known for this installer")
    version = _read_source(ctx, source, timeout)
    if source.main:
        version = numeric_part(version)
    if not version:
        return Latest("", "vendor-endpoint", "the release source did not answer")
    return Latest(version, "vendor-endpoint")


def _read_source(ctx: "Context", source: _Source, timeout: float) -> str:
    if source.kind == "claude":
        url = "https://downloads.claude.ai/claude-code-releases/" + _claude_channel(ctx)
        return clean_version(first_line(fetch_text(ctx, url, timeout) or ""))
    if source.kind == "grok":
        return _grok_latest(ctx, timeout)
    if source.kind == "text":
        return clean_version(first_line(fetch_text(ctx, source.arg, timeout) or ""))
    if source.kind == "regex":
        text = fetch_text(ctx, source.arg, timeout, _SCRIPT_MAX_BYTES) or ""
        found = re.search(source.pattern, text)
        return clean_version(found.group(1)) if found else ""
    if source.kind == "npm":
        return str(ctx.net.npm_latest(source.arg, timeout) or "")
    if source.kind == "pypi":
        return str(ctx.net.pypi_latest(source.arg, timeout) or "")
    return ""


def _claude_channel(ctx: "Context") -> str:
    """``autoUpdatesChannel`` from Claude Code settings: latest (default) or stable."""
    base = env_dir(ctx, "CLAUDE_CONFIG_DIR", home(ctx) / ".claude")
    data = read_json(base / "settings.json", _SETTINGS_MAX_BYTES)
    value = data.get("autoUpdatesChannel") if isinstance(data, dict) else None
    return value if value in _CLAUDE_CHANNELS else "latest"


def _grok_latest(ctx: "Context", timeout: float) -> str:
    channel = env_of(ctx).get("GROK_CHANNEL", "")
    if not channel:
        data = read_json(home(ctx) / ".grok" / "settings_cache.json", _SETTINGS_MAX_BYTES)
        value = data.get("release_channel") if isinstance(data, dict) else None
        channel = value if isinstance(value, str) else ""
    if not _GROK_CHANNEL.match(channel or ""):
        channel = "stable"
    for base in ("https://x.ai/cli/", "https://storage.googleapis.com/grok-build-public-artifacts/cli/"):
        version = clean_version(first_line(fetch_text(ctx, base + channel, timeout) or ""))
        if version:
            return version
    return ""


def installed_vendor(ctx: "Context", target: Target, channel: str) -> Optional[Installed]:
    """The installed copy of a vendor or script tool, versions normalized like its source.

    Searched: PATH, the vendor folders, then the commands' own home folders
    (``_COMMAND_HOMES``, ``_PROGRAM_FILES_HOMES``), which SSH sessions often
    lack on PATH. A copy under Program Files has machine scope.
    """
    allow_uv = _script_allows_uv(ctx, target)
    commands = known_commands(ctx, target)
    dirs = vendor_dirs(ctx) + command_dirs(ctx, commands) + program_files_dirs(ctx, commands)
    found = installed_by_commands(
        ctx, commands, channel, dirs, lambda path: vendor_copy(ctx, path, allow_uv=allow_uv),
    )
    if found is not None and machine_copy(ctx, found.path or ""):
        found = Installed(found.version, found.path, "machine", found.channel)
    source = _SOURCES.get(command_of(target))
    if found is None or source is None or not source.main:
        return found
    return Installed(numeric_part(found.version), found.path, found.scope, found.channel)


# ----- remove -------------------------------------------------------------------


def remove_command_action(ctx: "Context", target: Target, channel: str) -> Action:
    """Delete a vendor command from a user folder (the installers have no uninstall).

    Only a command in ``~/.local/bin`` or another vendor folder is removed.
    Version folders it points at are left for the cleanup pass. A command in
    its own home folder (``_COMMAND_HOMES``, pnpm) is removed with the other
    commands its installer put there, and nothing else in that folder.
    """
    allow_uv = _script_allows_uv(ctx, target)
    commands = known_commands(ctx, target)
    command = commands[0] if commands else ""
    found: Optional[str] = None
    for name in commands:
        candidate = find_vendor_command(ctx, name, allow_uv=allow_uv)
        if candidate and os.path.lexists(candidate):
            found = candidate
            break
    if not found:
        return empty_action(target, "remove", (command or target.package) + " is already removed.", result="skipped")
    shims = _home_shims(ctx, found)
    if shims:
        step = Step(argv=(python_executable(ctx), "-I", "-c", _DELETE_FILES_CODE) + shims,
                    label="remove " + ", ".join(os.path.basename(p) for p in shims)
                    + " from " + os.path.dirname(found))
        return Action(tool=target.package, op="remove", channel=channel, steps=(step,),
                      note="The rest of " + os.path.dirname(found) + " stays (packages and the store).")
    if not any(path_inside(found, d) for d in vendor_dirs(ctx)):
        return empty_action(target, "remove", "Left " + found + " alone: aiup removes vendor commands only from its user folders.")
    step = remove_file_step(ctx, found, "remove " + found)
    return Action(tool=target.package, op="remove", channel=channel, steps=(step,),
                  note="Settings and version folders stay; aiup remove moves user data to the Trash.")


# Deletes each file argument; exits 1 when any could not be removed, so the
# engine reports the copy as kept. Paths are arguments, never code.
_DELETE_FILES_CODE = (
    "import os, sys\n"
    "kept = 0\n"
    "for p in sys.argv[1:]:\n"
    "    try:\n"
    "        if os.path.lexists(p):\n"
    "            os.remove(p)\n"
    "            print('removed ' + p)\n"
    "    except OSError as e:\n"
    "        kept += 1\n"
    "        print('could not remove ' + p + ': ' + str(e.strerror or e))\n"
    "sys.exit(1 if kept else 0)\n"
)


def _home_shims(ctx: "Context", found: str) -> Tuple[str, ...]:
    """The installer's own command files beside ``found`` when it sits in its home folder, else ()."""
    owner = _home_owner(os.path.basename(found))
    folder = os.path.dirname(found)
    if not owner or not any(path_inside(folder, d) and path_inside(d, folder)
                            for d in command_dirs(ctx, (owner,))):
        return ()
    suffixes = _WINDOWS_SHIM_SUFFIXES if is_windows(ctx) else ("",)
    files: List[str] = []
    for name in _HOME_SHIMS.get(owner, (owner,)):
        for suffix in suffixes:
            candidate = os.path.join(folder, name + suffix)
            # Files and links only: a folder of the same name is never touched.
            if os.path.islink(candidate) or os.path.isfile(candidate):
                files.append(candidate)
    return tuple(files)


# ----- after an install or update -------------------------------------------------


def after_change(ctx: "Context", target: Target, installed: Installed,
                 op: str = "update") -> Tuple[str, Tuple[Step, ...]]:
    """Notes about where the new copy landed, and a PATH setup step when one helps.

    - Another copy runs first on PATH: "mise's uv runs first on PATH; the
      update went to ~/.local/bin." (version-manager copies are never removed).
    - The new copy's folder is not on PATH for this session: say so after an
      install (an update says nothing, so cron and SSH runs do not repeat it
      for every tool), and for a command's own home folder add ``path_setup_step``.
    """
    path = installed.path or ""
    if not path:
        return "", ()
    folder = os.path.dirname(path)
    name = os.path.basename(path)
    for suffix in (".exe", ".cmd", ".ps1", ".bat"):
        if is_windows(ctx) and name.lower().endswith(suffix):
            name = name[: -len(suffix)]
            break
    notes: List[str] = []
    first = which(ctx, name)
    if first and not _same_file(first, path):
        owner = version_manager_of(first)
        who = (owner + "'s " + name) if owner else ("The " + name + " at " + _short(ctx, first))
        notes.append(who + " runs first on PATH; the " + ("install" if op == "install" else "update")
                     + " went to " + _short(ctx, folder) + ".")
    steps: List[Step] = []
    if not _on_path(ctx, folder):
        if op == "install":
            notes.append("Installed to " + _short(ctx, folder) + ", which is not on PATH for this session.")
        if any(path_inside(folder, d) and path_inside(d, folder) for d in command_dirs(ctx, (name,))):
            step = path_setup_step(ctx, folder)
            if step is not None:
                steps.append(step)
    return " ".join(notes), tuple(steps)


def _same_file(a: str, b: str) -> bool:
    return os.path.normcase(real_path(a)) == os.path.normcase(real_path(b))


def _on_path(ctx: "Context", folder: str) -> bool:
    entries = env_of(ctx).get("PATH", "").split(os.pathsep)
    return any(path_inside(entry, folder) and path_inside(folder, entry) for entry in entries if entry)


def _short(ctx: "Context", path: str) -> str:
    """``path`` with the home folder written as ``~``."""
    base = str(home(ctx))
    if base and path_inside(path, base) and not path_inside(base, path):
        return "~" + path[len(base.rstrip("\\/")):]
    return path


# ----- old versions ---------------------------------------------------------------


def old_tool_versions(ctx: "Context") -> List[str]:
    """Old copies installers keep that are safe to delete now.

    Kept: the active version, anything changed in the last 30 minutes, and
    anything a running process uses. When the active version cannot be
    worked out, the whole folder is kept.
    """
    now = time.time()
    found: List[str] = []
    share = home(ctx) / ".local" / "share"
    for command in ("claude", "cursor-agent"):
        found.extend(_old_in_versions(ctx, command, share / command / "versions", now))
    found.extend(_old_agy(ctx, now))
    if not found:
        return found
    in_use = _paths_in_use(ctx)
    return [path for path in found if not _used(path, in_use)]


def old_versions_action(ctx: "Context", old: Optional[List[str]] = None) -> Optional[Action]:
    """A cleanup action for ``old_tool_versions``, or None when there is nothing to do.

    Runs only when ``AIUP_CLEANUP_CACHES`` is on. The engine runs it after
    updates (macOS ``post_update_cleanup``). A caller that already has the
    list passes it as ``old``, so the process scan runs once.
    """
    if not aiup_config(ctx).cleanup_caches:
        return None
    old = old_tool_versions(ctx) if old is None else old
    if not old:
        return None
    step = Step(argv=(python_executable(ctx), "-I", "-c", _DELETE_CODE) + tuple(old),
                label="remove " + str(len(old)) + " old tool versions", ok_codes=tuple(range(256)))
    return Action(tool="cleanup", op="remove", channel="vendor", steps=(step,))


def _old_in_versions(ctx: "Context", command: str, root: Path, now: float) -> List[str]:
    if not root.is_dir() or root.is_symlink():
        return []
    active = _active_version(ctx, command, root)
    if not active:
        return []
    old: List[str] = []
    for entry in sorted(root.iterdir()):
        if entry.name == active or entry.name.endswith(".aiup-delete"):
            continue
        if not _recent(entry, now):
            old.append(str(entry))
    return old


def _active_version(ctx: "Context", command: str, root: Path) -> str:
    """Name of the entry under ``root`` the command runs, or ""."""
    suffix = ".exe" if is_windows(ctx) else ""
    link = local_bin(ctx) / (command + suffix)
    resolved = real_path(str(link))
    base = real_path(str(root))
    if path_inside(resolved, base) and os.path.normcase(resolved) != os.path.normcase(base):
        return Path(os.path.relpath(resolved, base)).parts[0]
    if not is_windows(ctx) or not link.is_file():
        return ""
    # Windows copies the active build to local_bin, so ask it which one it is.
    out = read_command(ctx, (str(link), "--version"), max_bytes=64 * 1024) or ""
    names = {entry.name for entry in root.iterdir()}
    for word in re.findall(r"[0-9][0-9A-Za-z._+-]*", out):
        if word in names:
            return word
    return ""


def _old_agy(ctx: "Context", now: float) -> List[str]:
    folders = [local_bin(ctx)]
    if is_windows(ctx):
        from aiup.paths import local_appdata

        folders.append(local_appdata(env_of(ctx)) / "agy" / "bin")
    old: List[str] = []
    for folder in folders:
        if not folder.is_dir():
            continue
        for entry in sorted(folder.glob("agy.*.old")):
            if entry.is_file() and not _recent(entry, now):
                old.append(str(entry))
    return old


def _recent(path: Path, now: float) -> bool:
    try:
        return now - path.lstat().st_mtime < _RECENT_SECONDS
    except OSError:
        return True


def _used(path: str, in_use: Set[str]) -> bool:
    return any(path_inside(item, path) for item in in_use)


def _paths_in_use(ctx: "Context") -> Set[str]:
    """Executables and mapped files of running processes (Linux ``/proc``).

    Windows needs no list: a running build cannot be renamed, and the delete
    step renames before deleting. Other systems give an empty set.
    """
    used: Set[str] = set()
    proc = Path("/proc")
    if is_windows(ctx) or not proc.is_dir():
        return used
    for entry in proc.iterdir():
        if not entry.name.isdigit():
            continue
        try:
            used.add(os.readlink(str(entry / "exe")))
        except OSError:
            pass
        used.update(_mapped_files(entry / "maps"))
    return used


def _mapped_files(maps: Path) -> Set[str]:
    try:
        with open(maps, "r", encoding="utf-8", errors="replace") as handle:
            text = handle.read(_MAPS_MAX_BYTES)
    except OSError:
        return set()
    files: Set[str] = set()
    for line in text.splitlines():
        parts = line.split(None, 5)
        if len(parts) == 6 and parts[5].startswith("/"):
            files.add(parts[5].replace(" (deleted)", ""))
    return files


# ----- provider -----------------------------------------------------------------


class VendorProvider(Provider):
    """Tools that update themselves, with the install script as the fallback."""

    name = "vendor"
    oses = ALL_OSES
    scope = "user"
    lane = "vendor"
    exclusive = False
    targeted_update = True

    def available(self, ctx: "Context") -> bool:
        return True

    def installed(self, ctx: "Context", target: Target) -> Optional[Installed]:
        return installed_vendor(ctx, target, self.name)

    def latest(self, ctx: "Context", target: Target, timeout: float) -> Latest:
        return release_latest(ctx, target, timeout)

    def install(self, ctx: "Context", target: Target) -> Action:
        return self._script_only(ctx, target, "install")

    def update(self, ctx: "Context", target: Target) -> Action:
        """``CMD`` (for example ``claude update``), then the install script if it fails.

        A machine copy's updater (``tailscale update``) needs an elevated session;
        without one the engine defers it and says so. Fast CLI self-updaters
        listed in ``_UPDATER_IDLE_TIMEOUTS`` (such as ``hermes``) get a tighter
        non-interactive idle limit so post-update stalls (like a Windows
        dashboard restart prompt) do not hang for the full 20-minute default.
        """
        steps: List[Step] = []
        command = command_of(target)
        argv = tuple(target.update_command.split())
        exe = find_vendor_command(ctx, command)
        if exe and command in _SELF_UPDATING:
            return empty_action(target, "update", _SELF_UPDATING[command], result="self-updated")
        if exe and argv and batch_args_safe(exe, argv[1:]):
            idle = _UPDATER_IDLE_TIMEOUTS.get(command, STEP_IDLE_TIMEOUT)
            steps.append(Step(argv=(exe,) + argv[1:], label=target.update_command, on_fail="next",
                              privilege="elevated-required" if machine_copy(ctx, exe) else "none",
                              timeout=STEP_TIMEOUT, idle_timeout=idle))
        script = script_step(ctx, target.install_script, "run the installer from " + target.install_script) \
            if target.install_script else None
        if script is not None:
            steps.append(script)
        if not steps:
            if target.install_script:
                return empty_action(target, "update", script_refused_note(ctx, target.install_script))
            return empty_action(target, "update", "No updater found for " + (command or target.package) + ".")
        if steps[-1].on_fail == "next":
            steps[-1] = replace(steps[-1], on_fail="stop")
        return Action(tool=target.package, op="update", channel=self.name, steps=tuple(steps))

    def remove(self, ctx: "Context", target: Target) -> Action:
        return remove_command_action(ctx, target, self.name)

    def owns(self, ctx: "Context", path: str) -> Optional[Ownership]:
        return None

    def after_change(self, ctx: "Context", target: Target, installed: Installed,
                     op: str = "update") -> Tuple[str, Tuple[Step, ...]]:
        """Engine hook after a working install or update (see the module function)."""
        return after_change(ctx, target, installed, op)

    def _script_only(self, ctx: "Context", target: Target, op: str) -> Action:
        if not target.install_script:
            return empty_action(target, op, "The catalog lists no installer for " + target.package + ".")
        step = script_step(ctx, target.install_script, "run the installer from " + target.install_script)
        if step is None:
            return empty_action(target, op, script_refused_note(ctx, target.install_script))
        return Action(tool=target.package, op=op, channel=self.name, steps=(step,))
