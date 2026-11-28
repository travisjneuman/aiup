"""aiup system (Linux and Windows; new, section 7.3).

Runs each available system package manager's full upgrade after one [y/N]
question (none with ``settings system auto`` or ``--yes``). engine.run.run_system does
the work, including the refusals and the message when no manager is found.
"""

from __future__ import annotations

from typing import TYPE_CHECKING, Optional

from aiup.commands import _common
from aiup.engine.run import run_system

if TYPE_CHECKING:
    from aiup.cli import Args
    from aiup.engine.context import Context


def run(args: "Args", ctx: Optional["Context"]) -> int:
    """Full system upgrade."""
    ctx, _ = _common.need(args, ctx)
    if getattr(args, "assume_yes", False):
        ctx.system_approved = True  # --yes answers the one question in advance
    return run_system(ctx)
