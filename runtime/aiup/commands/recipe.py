"""aiup recipe [list | add ID | approve [ID] | path]: your own recipes (docs/recipes.md).

These commands work when ``aiup settings recipes`` is off too, and then say
so. ``approve`` needs a terminal: it shows each new or changed block and asks
``Run this recipe? [y/N]``. Nothing here runs a recipe's commands.
"""

from __future__ import annotations

from typing import TYPE_CHECKING, List, Mapping, Optional, Sequence

from aiup.catalog import recipes
from aiup.commands import _common
from aiup.errors import EXIT_FAILED, EXIT_OK, AiupError, UsageError

if TYPE_CHECKING:
    from aiup.cli import Args
    from aiup.engine.context import Context

NO_TERMINAL = "aiup recipe approve asks in a terminal; run it in one."


def run(args: "Args", ctx: Optional["Context"]) -> int:
    ctx, _ = _common.need(args, ctx)
    sub = args.subcommand or "list"
    words = list(args.words)
    if sub == "path":
        _print([str(recipes.recipes_path(ctx.dirs))])
        return EXIT_OK
    if sub == "add":
        return _add(ctx, words[0])
    if sub == "approve":
        return _approve(ctx, words[0] if words else "")
    if sub == "list":
        return _list(ctx)
    raise UsageError("expected: aiup recipe [list | add ID | approve [ID] | path]")


def _print(lines: Sequence[str]) -> None:
    out = _common.stdout()
    for line in lines:
        out.write(line + "\n")
    out.flush()


def _off_lines(ctx: "Context") -> List[str]:
    return [] if recipes.enabled(ctx) else [recipes.OFF_NOTE]


def _list(ctx: "Context") -> int:
    loaded = recipes.current(ctx)
    lines = ["Recipes file: " + str(loaded.path)]
    lines.extend(_off_lines(ctx))
    if loaded.error:
        _print(lines + [loaded.error])
        return EXIT_FAILED
    if not loaded.recipes:
        _print(lines + ["No recipes yet. Add one with: aiup recipe add ID"])
        return EXIT_OK
    approved = recipes.approvals(ctx)
    rows = [(recipe.id, _common.clean(recipe.label) or "-", _status(ctx, recipe, approved))
            for recipe in loaded.recipes]
    id_width = max(len("ID"), max(len(row[0]) for row in rows))
    label_width = max(len("LABEL"), max(len(row[1]) for row in rows))
    lines.append("")
    lines.append("{:<{}}  {:<{}}  {}".format("ID", id_width, "LABEL", label_width, "STATUS"))
    for recipe_id, label, state in rows:
        lines.append("{:<{}}  {:<{}}  {}".format(recipe_id, id_width, label, label_width, _common.clean(state)))
    _print(lines)
    return EXIT_OK


def _status(ctx: "Context", recipe: recipes.Recipe, approved: Mapping[str, str]) -> str:
    """The recipe's status; "off" in place of new, changed or approved while recipes are off."""
    state = recipes.status(recipe, approved)
    if not recipes.enabled(ctx) and state in ("new", "changed", "approved"):
        return "off"
    return state


def _add(ctx: "Context", recipe_id: str) -> int:
    path = recipes.recipes_path(ctx.dirs)
    if ctx.dry_run:
        if not recipes.valid_id(recipe_id):
            raise AiupError("Not a valid recipe ID: use 1 to 40 lowercase letters, digits and dashes, "
                            "starting with a letter or digit.")
        _print(["DRY-RUN: recipe add " + recipe_id])
        return EXIT_OK
    recipes.append_template(path, recipe_id, ctx.os_name)
    recipes.forget()
    _print(["Added a template for {} to {}.".format(recipe_id, path),
            "Edit it, then run: aiup recipe approve " + recipe_id] + _off_lines(ctx))
    return EXIT_OK


def _approve(ctx: "Context", recipe_id: str) -> int:
    loaded = recipes.current(ctx)
    if loaded.error:
        raise AiupError(loaded.error)
    approved = recipes.approvals(ctx)
    if recipe_id:
        recipe = loaded.get(recipe_id)
        if recipe is None:
            raise AiupError("No recipe named {} in {}.".format(recipe_id, loaded.path))
        if not recipe.here:
            raise AiupError("Recipe {} is for another system.".format(recipe_id))
        if recipe.error:
            raise AiupError("Recipe {} refused: {}".format(recipe_id, recipe.error))
        todo = [recipe] if approved.get(recipe.id) != recipe.digest else []
        if not todo:
            _print(["Recipe {} is already approved.".format(recipe_id)] + _off_lines(ctx))
            return EXIT_OK
    else:
        todo = [recipe for recipe in loaded.recipes
                if recipe.here and not recipe.error and approved.get(recipe.id) != recipe.digest]
        if not todo:
            _print(["Nothing to approve: every recipe for this system is approved."] + _off_lines(ctx))
            return EXIT_OK
    if ctx.dry_run:
        _print(["DRY-RUN: recipe approve " + recipe.id for recipe in todo])
        return EXIT_OK
    if not ctx.interactive:
        raise AiupError(NO_TERMINAL)
    lines: List[str] = []
    for recipe in todo:
        if recipes.ask(ctx, recipe, approved.get(recipe.id, "")):
            lines.append("Approved {}.".format(recipe.id))
        else:
            lines.append("Not approved: {} does not run.".format(recipe.id))
    _print(lines + _off_lines(ctx))
    return EXIT_OK
