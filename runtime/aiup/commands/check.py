"""aiup check [tools...] and aiup group check NAME (macOS: cmd_check, group-check).

A plain ``aiup check`` (no tools named) also lists the system updates that
``aiup system`` would install, from each system manager's own read-only
command: checkupdates on Arch (never a partial ``pacman -Sy``), ``apt list
--upgradable``, ``dnf check-update`` and ``zypper list-updates``. On Arch,
checkupdates downloads fresh databases into a private copy of them; the
system databases are not touched. The others read what is already cached.
Nothing runs with sudo. With ``--json`` they go in the ``system_updates``
field of the check document.
"""

from __future__ import annotations

import io
import json
from typing import TYPE_CHECKING, Dict, List, Optional

from aiup.commands import _common
from aiup.engine.check import run_check
from aiup.engine.prefs import IdRules, group_tools, load_preferences
from aiup.errors import EXIT_INTERRUPTED, EXIT_OK, AiupError

if TYPE_CHECKING:
    from aiup.catalog.loader import Catalog
    from aiup.cli import Args
    from aiup.engine.context import Context

SHOWN_UPDATES = 20


def run(args: "Args", ctx: Optional["Context"]) -> int:
    """Compare installed and latest versions. Changes nothing; 0 when the check ran."""
    ctx, catalog = _common.need(args, ctx)
    tools: List[str] = list(args.words)
    if args.invoked == "group":
        prefs = load_preferences(ctx.dirs, IdRules(set(catalog.ids())))
        tools = group_tools(prefs, args.words[0])
        if not tools:
            raise AiupError("Group is empty")
        return run_check(ctx, catalog, tools, show_all=args.show_unchanged)
    if tools:
        return run_check(ctx, catalog, tools, show_all=args.show_unchanged)
    if ctx.json_output:
        return _check_json(ctx, catalog, args.show_unchanged)
    code = run_check(ctx, catalog, tools, show_all=args.show_unchanged)
    if code != EXIT_OK:
        return code
    try:
        _print_pending(pending_system_updates(ctx))
    except KeyboardInterrupt:
        return EXIT_INTERRUPTED
    return code


def _check_json(ctx: "Context", catalog: "Catalog", show_all: bool) -> int:
    """The check document with ``system_updates`` added.

    The check writes its document to ``ctx.json_out``; it goes to a buffer
    first so the field can join it and stdout still gets one JSON document.
    """
    real = ctx.json_out
    buffer = io.StringIO()
    ctx.json_out = buffer
    try:
        code = run_check(ctx, catalog, (), show_all=show_all)
    finally:
        ctx.json_out = real
    text = buffer.getvalue()
    stream = real or _common.stdout()
    doc: object = None
    if text.strip():
        try:
            doc = json.loads(text)
        except ValueError:
            doc = None
    if code == EXIT_OK and isinstance(doc, dict):
        try:
            doc["system_updates"] = pending_system_updates(ctx)
        except KeyboardInterrupt:
            code = EXIT_INTERRUPTED
        json.dump(doc, stream, indent=2)
        stream.write("\n")
    else:
        stream.write(text)
    stream.flush()
    return code


def pending_system_updates(ctx: "Context") -> List[Dict[str, object]]:
    """One entry per system manager here that can list its pending updates. Reads only.

    Each entry: ``manager``, ``listed`` (False when the list could not be
    read), ``count``, ``updates`` (``name``, ``installed``, ``latest``) and a
    ``note`` that says where the list came from or why it is missing.
    """
    found: List[Dict[str, object]] = []
    for provider in ctx.providers():
        read = getattr(provider, "pending_system_updates", None)
        if read is None:
            continue
        try:
            rows, note = read(ctx)
        except (NotImplementedError, OSError, ValueError, AiupError):
            continue
        if rows is None and not note:
            continue
        updates = [{"name": _common.clean(name), "installed": _common.clean(old), "latest": _common.clean(new)}
                   for name, old, new in (rows or [])]
        found.append({"manager": provider.name, "listed": rows is not None, "count": len(updates),
                      "updates": updates, "note": _common.clean(note)})
    return found


def _print_pending(entries: List[Dict[str, object]]) -> None:
    if not entries:
        return
    out = _common.stdout()
    lines: List[str] = []
    for entry in entries:
        manager = str(entry["manager"])
        note = str(entry["note"])
        head = "System updates (" + manager + ")"
        if not entry["listed"]:
            lines.append("\n" + _common.ink(head, "220", out))
            lines.append("  " + note)
            continue
        raw = entry["updates"]
        updates = raw if isinstance(raw, list) else []
        if not updates:
            lines.append("\n" + _common.ink(head + ": none waiting", "81", out))
        else:
            count = _common.plural(len(updates), "update")
            lines.append("\n" + _common.ink(head + ": " + count + " for aiup system", "81", out))
            width = min(max(len(str(row["name"])) for row in updates[:SHOWN_UPDATES]), 32)
            for row in updates[:SHOWN_UPDATES]:
                old = str(row["installed"]) or "?"
                lines.append("  {:{w}} {} -> {}".format(str(row["name"]), old, str(row["latest"]), w=width))
            if len(updates) > SHOWN_UPDATES:
                lines.append("  … {} more · aiup check --json lists them all".format(len(updates) - SHOWN_UPDATES))
        if note:
            lines.append("  " + note)
    out.write("\n".join(lines) + "\n")
    out.flush()
