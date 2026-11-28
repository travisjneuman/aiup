"""aiup coverage [--all] [--new [--json]] (macOS: cmd_coverage).

Supported versus present tools per category, then detected software aiup
has no reviewed updater for. The macOS "Recognized media apps" section is
not shown here: those manual-update rows describe Mac apps only. Nor is
the "require explicit adoption" count: copies on channels aiup cannot
update are not read here, so the count would always be zero.

``--new`` lists what turned up and what went away since the last plain run
(``aiup.engine.seen``), each new item with one next step. It saves a
snapshot only when none exists yet, so the baseline stays the last run.
"""

from __future__ import annotations

import datetime
import json
import re
from typing import TYPE_CHECKING, Dict, List, Optional, Tuple

from aiup.commands import _common
from aiup.errors import EXIT_FAILED, EXIT_OK, AiupError, UsageError

if TYPE_CHECKING:
    from aiup.catalog.loader import Catalog
    from aiup.cli import Args
    from aiup.engine.context import Context

GAP_LIMIT = 12
NEW_SCHEMA = "aiup-coverage-new-v1"


def run(args: "Args", ctx: Optional["Context"]) -> int:
    """Print the coverage report, or with ``--new`` what changed since the last run."""
    ctx, catalog = _common.need(args, ctx)
    if bool(getattr(args, "new_only", False)):
        return run_new(ctx, catalog)
    if ctx.json_output:
        raise UsageError("--json works with aiup coverage --new")
    out = _common.stdout()
    show_all = bool(args.all_rows)
    copies = _common.installed_copies(ctx, catalog)
    offered = list(catalog.available_on(ctx.os_name))
    lines: List[str] = [_common.ink("\naiup · coverage", "141", out)]
    for category in catalog.tool_categories():
        members = [entry for entry in offered if entry.category == category.id]
        if not members:
            continue
        present = sum(1 for entry in members if entry.id in copies)
        lines.append("  {:18} {:3} present / {:3} supported".format(category.id, present, len(members)))

    lines.append("\n" + _common.ink("{} catalog tools present".format(len(copies)), "81", out))
    if show_all:
        for entry in offered:
            found = copies.get(entry.id)
            if not found:
                continue
            target, _ = found[0]
            lines.append("  {:22} Managed update contract · {} · {}".format(
                entry.id, target.channel, target.package or "official installer"))

    lines.append("\n" + _common.ink("Coverage gaps on this computer · candidates for reviewed adapters", "220", out))
    gaps = [item for item in _common.detected_items(ctx)
            if str(getattr(item, "population", "detected") or "detected") == "detected"]
    shown = gaps if show_all else gaps[:GAP_LIMIT]
    for item in shown:
        name = _common.clean(getattr(item, "name", "") or getattr(item, "id", ""))
        source = _common.clean(getattr(item, "source", "") or "unknown")
        lines.append("  {} · {} · detected only; updater not reviewed".format(name, source))
    if not gaps:
        lines.append("  None found.")
    if not show_all and len(gaps) > GAP_LIMIT:
        lines.append("  … {} more · aiup coverage --all or aiup inventory".format(len(gaps) - GAP_LIMIT))

    packages = _package_count(ctx, catalog)
    lines.append("\n  {} installed packages have explicit picker actions.".format(packages))
    lines.append("  Default updates cover system packages, installed catalog tools and enabled package lanes. "
                 "Detected-only software remains inspect-only.")
    out.write("\n".join(lines) + "\n")
    out.flush()
    return EXIT_OK


def _package_count(ctx: "Context", catalog: "Catalog") -> int:
    from aiup.commands import listing

    try:
        return len(listing.scan_packages(ctx, catalog))
    except (OSError, ValueError):
        return 0


# ----- aiup coverage --new ------------------------------------------------------------


def lane_modes(ctx: "Context", catalog: "Catalog") -> Dict[str, str]:
    """Package lane -> auto | report | off on this OS (``aiup settings extras``)."""
    from aiup.engine.prefs import IdRules, extras_lanes, lane_mode, load_preferences

    try:
        extras = load_preferences(ctx.dirs, IdRules(set(catalog.ids()))).extras
    except (OSError, ValueError, AiupError):
        extras = {}
    return {lane: lane_mode(extras, ctx.os_name, lane) for lane in extras_lanes(ctx.os_name)}


def suggestion(ctx: "Context", item_id: str, item: Optional[object], lanes: Dict[str, str]) -> Tuple[str, str, str]:
    """(action, text, command) for one new item.

    ``action`` is ``none`` (a plain run already updates it), ``system``
    (enable automatic system upgrades), ``lane`` (turn on that manager's
    package lane), ``recipe`` (write a recipe) or ``catalog`` (ask for a
    catalog entry).
    """
    from aiup.cli import ISSUES_URL as catalog_request

    if not item_id.startswith(("pkg:", "det:")):
        return "none", "in the catalog; a plain run updates it", ""
    if item_id.startswith("pkg:"):
        manager = item_id.split(":", 2)[1]
        if lanes.get(manager) == "auto":
            return "none", "the " + manager + " lane is on; a plain run updates it", ""
        if manager in lanes:
            command = "aiup settings extras " + manager + " auto"
            return "lane", "turn on the " + manager + " lane: " + command, command
        provider = ctx.provider(manager) if manager else None
        if provider is not None and (provider.lane == "system" or manager == "flatpak"):
            if ctx.settings.system == "report":
                command = "aiup settings system auto"
                return "system", "turn on system upgrades: " + command, command
            return "none", "covered by full system upgrades", ""
        return "catalog", "ask for a catalog entry: " + catalog_request, catalog_request
    recipe_id = recipe_id_for(item_id)
    if str(getattr(item, "kind", "") or "") == "command" and recipe_id:
        command = "aiup recipe add " + recipe_id
        return "recipe", "add a recipe: " + command, command
    return "catalog", "ask for a catalog entry: " + catalog_request, catalog_request


def recipe_id_for(item_id: str) -> str:
    """A recipe ID from a detected item's key (``det:path:Foo_Bar.exe`` gives ``foo-bar``), or ""."""
    from aiup.catalog.recipes import valid_id

    key = item_id.rsplit(":", 1)[-1]
    name = re.split(r"[\\/]", key)[-1].lower()
    for suffix in (".exe", ".cmd", ".bat", ".ps1"):
        if name.endswith(suffix):
            name = name[:-len(suffix)]
            break
    name = re.sub(r"[^a-z0-9]+", "-", name).strip("-")[:40].rstrip("-")
    return name if valid_id(name) else ""


def _since(saved: float) -> str:
    if saved <= 0:
        return "the last run"
    stamp = datetime.datetime.fromtimestamp(saved).strftime("%Y-%m-%d %H:%M")
    return "the last run (" + stamp + ")"


def run_new(ctx: "Context", catalog: "Catalog") -> int:
    """``aiup coverage --new``: new and gone ids since the snapshot the last plain run saved."""
    from aiup.engine import seen

    ctx.say("  Reading what is installed…")
    now = seen.current(ctx, catalog)
    previous = seen.load(ctx)
    first = previous is None
    new: List[str] = []
    gone: List[str] = []
    saved_at = 0.0
    save_error = ""
    if previous is None:
        try:
            seen.save(ctx, now.ids)
        except (OSError, AiupError) as exc:
            save_error = str(exc)[:200] or type(exc).__name__
    else:
        before, saved_at = previous
        new, gone = sorted(now.ids - before), sorted(before - now.ids)
    lanes = lane_modes(ctx, catalog) if new else {}
    rows = [_new_row(ctx, item_id, now.items.get(item_id), lanes) for item_id in new]
    if ctx.json_output:
        doc: Dict[str, object] = {
            "schema": NEW_SCHEMA, "platform": ctx.os_name, "first": first,
            "since": int(saved_at) if saved_at > 0 else None,
            "saved": first and not save_error,
            "new": rows, "gone": [{"id": item_id} for item_id in gone],
        }
        stream = ctx.json_out or _common.stdout()
        json.dump(doc, stream, indent=2)
        stream.write("\n")
        stream.flush()
    else:
        _print_new(first, saved_at, save_error, rows, gone)
    return EXIT_FAILED if save_error else EXIT_OK


def _new_row(ctx: "Context", item_id: str, item: Optional[object], lanes: Dict[str, str]) -> Dict[str, object]:
    action, text, command = suggestion(ctx, item_id, item, lanes)
    name = _common.clean(getattr(item, "name", "") or "") if item is not None else ""
    return {"id": item_id, "name": name, "action": action, "suggestion": text, "command": command}


def _print_new(first: bool, saved_at: float, save_error: str, rows: List[Dict[str, object]],
               gone: List[str]) -> None:
    out = _common.stdout()
    lines: List[str] = [_common.ink("\naiup · new since the last run", "141", out)]
    if first:
        if save_error:
            lines.append("  No snapshot from an earlier run, and one could not be saved: " + save_error)
        else:
            lines.append("  No snapshot from an earlier run yet, so aiup saved one now.")
            lines.append("  After the next plain run, aiup coverage --new shows what changed.")
        out.write("\n".join(lines) + "\n")
        out.flush()
        return
    since = _since(saved_at)
    if not rows and not gone:
        lines.append("  Nothing new and nothing gone since " + since + ".")
    if rows:
        lines.append("\n" + _common.ink("{} new since {}".format(len(rows), since), "81", out))
        for row in rows:
            item_id = _common.clean(row["id"])
            name = str(row["name"])
            label = item_id if not name or name in item_id else name + " (" + item_id + ")"
            lines.append("  " + label)
            lines.append("    " + str(row["suggestion"]))
    if gone:
        lines.append("\n" + _common.ink("{} gone since {}".format(len(gone), since), "220", out))
        for item_id in gone:
            lines.append("  " + _common.clean(item_id))
    out.write("\n".join(lines) + "\n")
    out.flush()
