"""aiup check [tools...] and aiup group check NAME (macOS: cmd_check, group-check).

A plain ``aiup check`` (no tools named) includes pending system updates from
each manager's read-only listing. With ``--json`` they go in ``system_updates``.
"""

from __future__ import annotations

import io
import json
from typing import TYPE_CHECKING, List, Optional

from aiup.commands import _common
from aiup.engine.check import run_check
from aiup.engine.prefs import IdRules, group_tools, load_preferences
from aiup.engine.run import pending_system_updates, system_update_lines
from aiup.errors import EXIT_INTERRUPTED, EXIT_OK, AiupError

if TYPE_CHECKING:
    from aiup.catalog.loader import Catalog
    from aiup.cli import Args
    from aiup.engine.context import Context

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
        lines = system_update_lines(pending_system_updates(ctx))
        if lines:
            out = _common.stdout()
            out.write("\n".join(lines) + "\n")
            out.flush()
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


