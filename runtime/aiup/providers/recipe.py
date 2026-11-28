"""User recipes as a channel: ``usr:ID`` items (catalog/recipes.py, docs/recipes.md).

The target's package is the recipe ID. Every read and step checks that the
recipe is still approved, present and free of errors, so a recipe edited
after the plan never runs. The version and latest commands run as reads
(stdin closed, 30 seconds, output capped, in the home folder); the update
command is the one step, through sudo when the recipe says ``sudo yes``.

``available`` is False so the channel stays out of the lists of package
managers (doctor, inventory); the plan finds it with ``ctx.provider``.
"""

from __future__ import annotations

from typing import TYPE_CHECKING, Optional, Sequence, Tuple

from aiup.catalog import recipes
from aiup.model import Action, Installed, Latest, Step, Target
from aiup.paths import home_dir
from aiup.providers.base import Provider

if TYPE_CHECKING:
    from aiup.engine.context import Context

NO_LATEST = "this recipe has no latest command, so aiup cannot read versions yet"
NOT_RUNNABLE = "The recipe is off, changed, not approved or no longer present."
SELF_UPDATER_NOTE = "Ran its own updater."


class RecipeProvider(Provider):
    name = recipes.CHANNEL
    oses = frozenset({"linux", "windows"})
    scope = "user"
    lane = "main"

    def available(self, ctx: "Context") -> bool:
        return False

    def installed(self, ctx: "Context", target: Target) -> Optional[Installed]:
        recipe = recipes.runnable(ctx, target.package)
        if recipe is None:
            return None
        version = _read(ctx, recipe.version, recipe.match)
        return Installed(version, recipe.present, "system" if recipe.sudo else "user", self.name)

    def latest(self, ctx: "Context", target: Target, timeout: float) -> Latest:
        recipe = recipes.runnable(ctx, target.package)
        if recipe is None:
            return Latest("", self.name, NOT_RUNNABLE)
        if not recipe.latest:
            return Latest("", self.name, NO_LATEST)
        version = _read(ctx, recipe.latest, recipe.latest_match)
        if not version:
            return Latest("", self.name, "the latest command gave no version")
        return Latest(version, self.name)

    def update(self, ctx: "Context", target: Target) -> Action:
        tool = recipes.PREFIX + target.package
        recipe = recipes.runnable(ctx, target.package)
        if recipe is None:
            return Action(tool, "update", self.name, (), NOT_RUNNABLE, "deferred")
        step = Step(argv=recipe.update, label=" ".join(recipe.update),
                    privilege="sudo" if recipe.sudo else "none",
                    interactive=recipe.sudo and bool(ctx.interactive),
                    timeout=float(recipe.timeout), cwd=str(home_dir(ctx.os_name, ctx.env)))
        return Action(tool, "update", self.name, (step,))

    def install(self, ctx: "Context", target: Target) -> Action:
        return Action(recipes.PREFIX + target.package, "install", self.name, (),
                      "A recipe only updates a tool that is already installed.", "failed")

    def remove(self, ctx: "Context", target: Target) -> Action:
        return Action(recipes.PREFIX + target.package, "remove", self.name, (),
                      "aiup does not remove a tool covered by a recipe.", "skipped")

    def after_change(self, ctx: "Context", target: Target, after: Installed,
                     op: str) -> Tuple[str, Sequence[Step]]:
        """The row note for a recipe without a latest command: its update checks for itself."""
        recipe = recipes.runnable(ctx, target.package)
        if recipe is not None and not recipe.latest:
            return SELF_UPDATER_NOTE, ()
        return "", ()


def _read(ctx: "Context", argv: Tuple[str, ...], pattern: str) -> str:
    """The version a read command prints, or "" when it gives none."""
    home = str(home_dir(ctx.os_name, ctx.env))
    result = ctx.run_read(argv, timeout=recipes.READ_TIMEOUT, max_bytes=recipes.OUTPUT_LIMIT, cwd=home)
    if result.error and not result.stdout and not result.stderr:
        return ""
    return recipes.find_version(result.stdout, result.stderr, pattern)


PROVIDER = RecipeProvider()
