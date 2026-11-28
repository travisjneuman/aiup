"""What the last plain run saw installed, for ``aiup coverage --new``.

The snapshot is ``<state>/inventory-seen.json`` (schema ``aiup-seen-v1``,
mode 600, written through a temp file and a rename). It holds the ids of
everything aiup saw: catalog tools with an installed copy, packages
(``pkg:<manager>:<name>``) and detected-only items (``det:<source>:<key>``).
Ids are stored as plain text because the file never leaves this computer.
Nothing here sends anything anywhere.

A plain run compares what it sees now with the snapshot, prints one line
when something new turned up, then saves the new snapshot.
``aiup coverage --new`` shows the same comparison and saves a snapshot only
when none exists yet, so it never moves the baseline a run compares with.

Both read the cheap detection pass only, so the two always compare the
same kind of list.
"""

from __future__ import annotations

import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import TYPE_CHECKING, Dict, Iterable, List, Optional, Set, Tuple

from aiup.engine.cache import atomic_write_json, read_json
from aiup.errors import AiupError

if TYPE_CHECKING:
    from aiup.catalog.loader import Catalog
    from aiup.engine.context import Context
    from aiup.model import CatalogEntry

SCHEMA = "aiup-seen-v1"
FILE_NAME = "inventory-seen.json"
MAX_BYTES = 8 * 1024 * 1024
MAX_IDS = 50000
MAX_ID_LENGTH = 512

_ERRORS = (OSError, ValueError, NotImplementedError, AiupError)


class Seen:
    """What one pass found: every id, plus the inventory item behind each pkg: or det: id."""

    def __init__(self, ids: Set[str], items: Dict[str, object]) -> None:
        self.ids = ids
        self.items = items


def snapshot_path(ctx: "Context") -> Path:
    """``<state>/inventory-seen.json``."""
    return Path(ctx.dirs.state) / FILE_NAME


def _usable(item_id: str) -> bool:
    """False for ids with control characters, outer spaces or no text (they cannot be shown safely)."""
    if not item_id or item_id != item_id.strip() or len(item_id) > MAX_ID_LENGTH:
        return False
    return not any(ord(ch) < 32 or 0x7F <= ord(ch) < 0xA0 for ch in item_id)


def _catalog_ids(ctx: "Context", catalog: "Catalog") -> Set[str]:
    """Catalog tools offered here with at least one installed copy (read in parallel)."""
    from aiup.engine.channels import find_copies

    entries = list(catalog.available_on(ctx.os_name))
    if not entries:
        return set()

    def one(entry: "CatalogEntry") -> bool:
        try:
            return bool(find_copies(entry, ctx))
        except _ERRORS:
            return False

    workers = max(1, min(len(entries), ctx.config.check_workers))
    with ThreadPoolExecutor(max_workers=workers) as pool:
        found = list(pool.map(one, entries))
    return {entry.id for entry, present in zip(entries, found) if present}


def _package_id(item: object) -> str:
    """The ``pkg:`` id for a package row (the same rule ``aiup list`` uses)."""
    row_id = str(getattr(item, "id", "") or "")
    if row_id.startswith("pkg:"):
        return row_id
    owner = getattr(item, "owner", None)
    manager = str(getattr(owner, "manager", "") or "")
    package = str(getattr(owner, "package", "") or "")
    return "pkg:" + manager + ":" + package if manager and package else ""


def _inventory_items(ctx: "Context") -> Dict[str, object]:
    """pkg: and det: ids from the cheap detection pass, each with its item."""
    try:
        from aiup.detect import merge  # type: ignore[import-not-found]
    except ModuleNotFoundError as exc:
        if exc.name in ("aiup.detect", "aiup.detect.merge"):
            return {}
        raise
    inv = merge.inventory(ctx, include_slow=False)
    found: Dict[str, object] = {}
    for item in inv.packages:
        row_id = _package_id(item)
        if _usable(row_id):
            found.setdefault(row_id, item)
    for item in inv.detected:
        row_id = str(getattr(item, "id", "") or "")
        if row_id.startswith("det:") and _usable(row_id):
            found.setdefault(row_id, item)
    return found


def current(ctx: "Context", catalog: "Catalog") -> Seen:
    """Everything aiup sees here now. Reads only; Ctrl-C propagates."""
    ids = {item_id for item_id in _catalog_ids(ctx, catalog) if _usable(item_id)}
    try:
        items = _inventory_items(ctx)
    except _ERRORS:
        items = {}
    ids.update(items)
    return Seen(ids, items)


def load(ctx: "Context") -> Optional[Tuple[Set[str], float]]:
    """(ids, saved time) from the snapshot, or None when there is none or it cannot be read."""
    data = read_json(snapshot_path(ctx), MAX_BYTES)
    if not isinstance(data, dict) or data.get("schema") != SCHEMA:
        return None
    raw = data.get("ids")
    if not isinstance(raw, list):
        return None
    ids = {value for value in raw[:MAX_IDS] if isinstance(value, str) and _usable(value)}
    saved = data.get("saved")
    return ids, float(saved) if isinstance(saved, (int, float)) else 0.0


def diff(ctx: "Context", now: Iterable[str]) -> Optional[Tuple[List[str], List[str]]]:
    """(new, gone) ids, sorted, compared with the snapshot. None when there is no snapshot yet."""
    previous = load(ctx)
    if previous is None:
        return None
    before = previous[0]
    after = set(now)
    return sorted(after - before), sorted(before - after)


def save(ctx: "Context", now: Iterable[str]) -> None:
    """Write the snapshot (mode 600, atomic). Raises AiupError or OSError when it cannot."""
    ids = sorted({item_id for item_id in now if _usable(item_id)})[:MAX_IDS]
    atomic_write_json(snapshot_path(ctx), {"schema": SCHEMA, "saved": int(time.time()), "ids": ids})
