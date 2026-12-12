"""Editor extensions for VS Code and its family (design doc sections 6.3 and 6.8).

Channel ``vscode-ext``. One bulk job for every editor whose command line
can update its extensions: VS Code, VS Code Insiders, VSCodium, Cursor and
Windsurf, with ``CLI --update-extensions``. aiup uses an editor only when
its command is on PATH and its ``--help`` lists that option (asked once
per run); an older editor is left alone.

An editor whose user ``settings.json`` sets ``"extensions.autoUpdate":
false`` is skipped, and the row says so: you turned updates off there. The
file may hold comments and trailing commas, so aiup strips those before it
reads it, and falls back to a plain text search when it still does not parse.

The editor checks the extension versions itself, so aiup cannot say ahead
of time which ones will change. The count shown is the number of
extensions installed in those editors. Extensions also show up in
detection (``detect.ondemand``); this provider adds no inventory rows, so
they are never listed twice.
"""

from __future__ import annotations

import json
import re
import threading
from pathlib import Path
from typing import TYPE_CHECKING, Dict, Iterable, List, NamedTuple, Optional, Sequence, Tuple

from aiup import paths
from aiup.engine.cache import read_json, read_text_bounded
from aiup.model import Action, Installed, Latest, PackageRecord, Step, Target
from aiup.providers.base import Provider, is_bulk
from aiup.providers.script import (
    ALL_OSES, batch_args_safe, empty_action, env_dir, env_of, home, is_windows, os_name, which,
)

if TYPE_CHECKING:
    from aiup.engine.context import Context

UPDATE_OPTION = "--update-extensions"
AUTO_UPDATE_KEY = "extensions.autoUpdate"
# (editor, command, extensions folder under the home folder, user data folder name);
# the folders match detect.ondemand.extension_dirs.
EDITORS: Tuple[Tuple[str, str, Tuple[str, ...], str], ...] = (
    ("VS Code", "code", (".vscode", "extensions"), "Code"),
    ("VS Code Insiders", "code-insiders", (".vscode-insiders", "extensions"), "Code - Insiders"),
    ("VSCodium", "codium", (".vscode-oss", "extensions"), "VSCodium"),
    ("Cursor", "cursor", (".cursor", "extensions"), "Cursor"),
    ("Windsurf", "windsurf", (".windsurf", "extensions"), "Windsurf"),
)
_HELP_TIMEOUT = 15.0
_UPDATE_TIMEOUT = 15 * 60.0
_LIST_MAX = 8 * 1024 * 1024
_SETTINGS_MAX = 4 * 1024 * 1024
# The ``--help`` answer of each editor command, kept for the whole run.
_HELP: Dict[str, bool] = {}
_HELP_LOCK = threading.Lock()
# Comments and strings in a settings file, and a comma right before a closing bracket.
_JSONC_TOKEN = re.compile(r'"(?:\\.|[^"\\])*"|//[^\n]*|/\*.*?\*/', re.DOTALL)
_TRAILING_COMMA = re.compile(r",(\s*[}\]])")
_AUTO_UPDATE_OFF = re.compile(r'"extensions\.autoUpdate"\s*:\s*false\b')


class Editor(NamedTuple):
    """One editor whose command line updates its extensions."""

    label: str
    cli: str
    folder: Path
    auto_update_off: bool = False   # its user settings turn extension updates off


def _supports_update(ctx: "Context", cli: str) -> bool:
    """True when ``cli --help`` lists ``--update-extensions``; asked once per command for the run."""
    with _HELP_LOCK:
        if cli in _HELP:
            return _HELP[cli]
    try:
        result = ctx.run_read((cli, "--help"), _HELP_TIMEOUT, 256 * 1024)
    except (OSError, ValueError):
        result = None
    text = (getattr(result, "stdout", "") or "") + (getattr(result, "stderr", "") or "")
    found = UPDATE_OPTION in text
    with _HELP_LOCK:
        _HELP[cli] = found
    return found


def user_settings(ctx: "Context", data_name: str) -> Path:
    """The editor's user ``settings.json``: under %APPDATA%, Application Support or ``$XDG_CONFIG_HOME``."""
    if is_windows(ctx):
        base = paths.roaming_appdata(env_of(ctx))
    elif os_name(ctx) == "darwin":
        base = home(ctx) / "Library" / "Application Support"
    else:
        base = env_dir(ctx, "XDG_CONFIG_HOME", home(ctx) / ".config")
    return base / data_name / "User" / "settings.json"


def _strip_jsonc(text: str) -> str:
    """``text`` without comments and trailing commas; strings stay as they are."""
    def keep(match: "re.Match[str]") -> str:
        token = match.group(0)
        return token if token.startswith('"') else ""
    no_comments = _JSONC_TOKEN.sub(keep, text)
    return _TRAILING_COMMA.sub(r"\1", no_comments)


def auto_update_off(path: Path) -> bool:
    """True when the settings file sets ``"extensions.autoUpdate": false``; a missing file is False."""
    text = read_text_bounded(path, _SETTINGS_MAX)
    if not text:
        return False
    try:
        data = json.loads(_strip_jsonc(text.lstrip("\ufeff")))
    except ValueError:
        return bool(_AUTO_UPDATE_OFF.search(_strip_jsonc(text)))
    return isinstance(data, dict) and data.get(AUTO_UPDATE_KEY) is False


def editors(ctx: "Context") -> List[Editor]:
    """Editors on PATH whose command line has ``--update-extensions``, skipped ones included."""
    found: List[Editor] = []
    for label, command, parts, data_name in EDITORS:
        cli = which(ctx, command)
        if not cli or not _supports_update(ctx, cli):
            continue
        found.append(Editor(label, cli, home(ctx).joinpath(*parts),
                            auto_update_off(user_settings(ctx, data_name))))
    return found


def active_editors(ctx: "Context") -> List[Editor]:
    """The editors a run updates: those whose settings leave extension updates on."""
    return [e for e in editors(ctx) if not e.auto_update_off]


def skip_note(found: Sequence[Editor]) -> str:
    """The row note for editors whose settings turn extension updates off, else ""."""
    off = [e.label for e in found if e.auto_update_off]
    if not off:
        return ""
    return "Skipped {}: {} is false in its settings, so aiup leaves its extensions alone.".format(
        ", ".join(off), AUTO_UPDATE_KEY)


def _extensions(folder: Path) -> List[Tuple[str, str]]:
    data = read_json(folder / "extensions.json", _LIST_MAX)
    out: List[Tuple[str, str]] = []
    for row in data if isinstance(data, list) else ():
        identifier = row.get("identifier") if isinstance(row, dict) else None
        ident = identifier.get("id") if isinstance(identifier, dict) else None
        version = row.get("version") if isinstance(row, dict) else None
        if isinstance(ident, str) and ident:
            out.append((ident, version if isinstance(version, str) else ""))
    return out


class VscodeExtensionsProvider(Provider):
    """Extensions of the VS Code family, updated by each editor's command line."""

    name = "vscode-ext"
    oses = ALL_OSES
    scope = "user"
    lane = "editor"
    exclusive = False
    targeted_update = True
    bulk_only = True
    bulk_label = "extensions"

    def available(self, ctx: "Context") -> bool:
        return bool(editors(ctx))

    def unavailable_reason(self, ctx: "Context") -> str:
        if any(which(ctx, command) for _, command, _, _ in EDITORS):
            return "no editor command line here has " + UPDATE_OPTION
        return ""

    def extras(self, ctx: "Context") -> Iterable[PackageRecord]:
        records: List[PackageRecord] = []
        for editor in active_editors(ctx):
            records.extend(PackageRecord(self.name, ident, version, "user", True)
                           for ident, version in _extensions(editor.folder))
        return tuple(records)

    def installed(self, ctx: "Context", target: Target) -> Optional[Installed]:
        if not is_bulk(target):
            return None
        found = editors(ctx)
        if not found:
            return None
        # Count the editors a run updates; when settings turn every one off, count them all,
        # so the row still shows and says why nothing runs.
        counted = [e for e in found if not e.auto_update_off] or found
        count = sum(len(_extensions(e.folder)) for e in counted)
        unit = "extension" if count == 1 else "extensions"
        return Installed("{} {}".format(count, unit), counted[0].cli, "user", self.name)

    def latest(self, ctx: "Context", target: Target, timeout: float) -> Latest:
        return Latest("", self.name, "each editor checks its extension versions while it updates them")

    def install(self, ctx: "Context", target: Target) -> Action:
        return empty_action(target, "install", "Install extensions from the editor or with: code --install-extension ID")

    def update(self, ctx: "Context", target: Target) -> Action:
        note = skip_note(editors(ctx))
        steps = self.bulk_update(ctx, ("*",), ())
        if not steps:
            return empty_action(target, "update", note or "No editor here can update its extensions "
                                "from the command line.", "skipped")
        return Action(tool=target.package, op="update", channel=self.name, steps=tuple(steps), note=note)

    def bulk_update(self, ctx: "Context", names: Sequence[str], skip: Sequence[str]) -> List[Step]:
        """``CLI --update-extensions`` for each editor that has it and whose settings leave updates on.

        One editor cannot skip one extension.
        """
        steps: List[Step] = []
        for editor in active_editors(ctx):
            if not batch_args_safe(editor.cli, (UPDATE_OPTION,)):
                continue
            steps.append(Step(argv=(editor.cli, UPDATE_OPTION), label=editor.label + ": update extensions",
                              timeout=_UPDATE_TIMEOUT))
        return steps

    def remove(self, ctx: "Context", target: Target) -> Action:
        return empty_action(target, "remove", "Remove extensions from the editor or with: code --uninstall-extension ID")
