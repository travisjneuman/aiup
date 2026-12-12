"""Run one planned job: live check, steps, verify, retire old copies (port of macOS ``run_tool_update``).

Every step goes through :mod:`aiup.engine.privilege` first. A step that may
not run defers the tool with the reason; nothing is elevated without the
rules there. Script steps download their installer into a private folder
first and remove it afterwards. The installed version is read live before
and after the change (macOS ``mutation_authoritative_preflight``); caches are
never trusted for a mutation.

Provider hooks used here: ``lock_held`` before any step, ``explain_exit``
for every finished step, ``forget`` after every step that ran, and
``after_change`` (notes and a PATH step) after a working install or update.
An action without steps is never a success (``plan.empty_result``).

When a step of an install or update fails, the version is read again
before any fallback runs and after the last failure: a version that moved
up counts as updated, with a warning, and no fallback runs. A vendor
install script that would run as a fallback runs only with a terminal, as an
interactive step on that terminal (never in a parallel lane). With a
terminal no step gets an idle limit: a prompt there prints nothing to the
pipe. Install scripts must come from the catalog URL's host
(``net.installer_host_ok``); a Windows run that is elevated, or cannot tell,
keeps them in a folder only Administrators and SYSTEM can open. Log lines
and notes go through ``redact``.
"""

from __future__ import annotations

import os
import secrets
import shutil
import sys
import threading
import time
from collections.abc import Mapping as AbcMapping
from contextlib import contextmanager
from dataclasses import dataclass, field, replace
from pathlib import Path
from typing import TYPE_CHECKING, Callable, Dict, Iterator, List, Mapping, Optional, Sequence, Set, Tuple

from aiup.errors import AiupError
from aiup.model import Installed, Latest, Step, Target
from aiup.paths import ensure_dir, private_mkdir, refuse_symlink
from aiup.platform import proc
from aiup.versions import scheme_for, version_cmp

from aiup.engine.channels import Copy, channel_label, hook_for, retire_label, write_method
from aiup.engine.lanes import Gate, Sink
from aiup.engine.latest import forget
from aiup.engine.net import HostRefused, NetError
from aiup.engine.plan import Job, empty_result, plan_note
from aiup.engine.privilege import (NEEDS_TERMINAL, SUDO_NEEDS_TERMINAL, PrivilegeDecision, confirm_step, decide,
                                   sudo_password_refused, wrapped_argv)
from aiup.engine.report import INTERRUPTED_NOTE, Row, is_bulk_count, log_warning, row_for

try:
    from aiup.redact import redact
except ImportError:  # an older runtime without the redaction rules
    def redact(text: str) -> str:
        return text

if TYPE_CHECKING:
    from aiup.engine.context import Context
    from aiup.engine.report import Progress, Report
    from aiup.platform.proc import StepResult
    from aiup.providers.base import Provider

FILE_PLACEHOLDER = "{file}"
# What a provider's explain_exit may turn a failed step into ("" keeps failed).
EXIT_RESULTS = frozenset({"failed", "deferred", "cancelled", "skipped", "unchanged", "self-updated"})
METADATA_TTL = 900.0
STEP_GRACE = 5.0
_BOMS = (b"\xef\xbb\xbf", b"\xff\xfe", b"\xfe\xff")


@dataclass
class RunState:
    """What every job of one run shares."""

    ctx: "Context"
    report: "Report"
    progress: Optional["Progress"]
    cancel: threading.Event = field(default_factory=threading.Event)
    gate: Gate = field(default_factory=Gate)
    upgraded: Set[str] = field(default_factory=set)     # non-targeted providers already run
    refreshed: Set[str] = field(default_factory=set)    # metadata refreshed this run
    system_started: Set[str] = field(default_factory=set)  # system actions and firmware updates that ran
    post_system_outdated: Dict[str, Optional[Mapping[str, Latest]]] = field(default_factory=dict)
    lock: threading.Lock = field(default_factory=threading.Lock)

    @property
    def interrupted(self) -> bool:
        """True once Ctrl-C was pressed."""
        return self.cancel.is_set()


@dataclass(frozen=True)
class Outcome:
    """How a job or a list of steps ended."""

    result: str          # completed | failed | deferred | cancelled | skipped | ok, or a provider's exit reading
    note: str = ""       # with "ok": notes the steps left (a restart is needed ...)
    after: str = ""
    warning: bool = False   # the row gets a warning (a step failed after the version moved up)
    detail: str = ""        # a failed step's reading: "exit 1", "timed out after 60 minutes" ...


_OK = Outcome("ok")


def _log(sink: Sink, text: str) -> None:
    """One redacted line in the job's log."""
    sink.log.write(redact(text))


def failure_note(label: str, detail: str, tool: str) -> str:
    """``Failed: npm install -g x (exit 1). aiup logs x shows the output.``"""
    return "Failed: {} ({}). aiup logs {} shows the output.".format(label, detail, tool)


# ----- one job ----------------------------------------------------------------------


def skipped_row(job: Job) -> Row:
    """The row for a job the plan already settled (skipped, current, deferred ...)."""
    row = row_for(job.tool, job.category, job.channel, job.before)
    row.result = "current" if job.status == "current" else job.status
    row.note = job.note
    if job.status == "self-updated":
        row.after = job.before
    return row


def execute_job(state: RunState, job: Job, sink: Sink, in_lane: bool) -> Row:
    """Run one planned job and return its finished row (not yet recorded)."""
    row = row_for(job.tool, job.category, job.channel, job.before)
    row.start = sink.size()
    began = time.monotonic()
    _log(sink, "========== TOOL START: " + job.tool + " ==========")
    try:
        outcome, before = _work(state, job, sink, in_lane)
    except KeyboardInterrupt:
        state.cancel.set()
        outcome, before = Outcome("cancelled", INTERRUPTED_NOTE), job.before
    row.before = before
    row.after = outcome.after or before
    row.result = outcome.result
    row.note = _join(plan_note(job), outcome.note) if outcome.result in ("completed", "updated") else outcome.note
    marker = {"completed": "DONE", "updated": "DONE", "unchanged": "DONE",
              "cancelled": "INTERRUPTED"}.get(outcome.result, outcome.result.upper())
    _log(sink, "========== TOOL " + marker + ": " + job.tool + " ==========")
    row.end = sink.size()
    row.duration = int(time.monotonic() - began)
    if outcome.warning:
        row.warning = True
    warning = (log_warning(sink.path, row.start, row.end, job.tool, job.channel)
               if outcome.result != "cancelled" else "")
    if warning:
        row.warning = True
        row.note = _join(row.note, warning)
    return row


def _join(*parts: str) -> str:
    return " ".join(part for part in parts if part)


def _work(state: RunState, job: Job, sink: Sink, in_lane: bool) -> Tuple[Outcome, str]:
    """(outcome, version before)."""
    ctx, provider, target, action = state.ctx, job.provider, job.target, job.action
    if job.system_manager and provider is not None and target is not None:
        return _after_system(state, job, provider, target), job.before
    if provider is None or target is None or action is None:
        return Outcome("failed", job.note or "Nothing planned."), job.before
    live = _installed(ctx, provider, target)
    before = (live.version or "unknown") if live is not None else job.before
    if job.op == "update" and live is None:
        again = "." if job.package or job.tool.startswith("usr:") else (
            "; aiup only " + job.tool + " installs it again.")
        return Outcome("skipped", "No longer installed through " + channel_label(target.channel) + again), job.before
    held = lock_note(ctx, provider)
    if held:
        return Outcome("deferred", held), before
    if not provider.targeted_update and _already_upgraded(state, provider):
        after = _installed(ctx, provider, target)
        return Outcome("completed", "Updated by this run's full system upgrade.",
                       after.version if after is not None else before), before
    refreshed = _refresh(state, job, provider, sink, in_lane)
    if refreshed.result in ("deferred", "cancelled"):
        return refreshed, before
    retire_first = hook_for(job.tool).retire_first and bool(job.retire)
    if retire_first:
        removed = retire_copies(state, job, job.retire, sink, in_lane, stop_on_failure=True)
        if removed.result != "ok":
            note = removed.note if removed.result == "cancelled" else (
                "Could not remove the copy from " + retire_label(job.retire) + "; nothing was installed."
                + (" " + removed.note if removed.note else ""))
            return Outcome(_result_of(removed), note), before
    bulk_before = (_bulk_snapshot(ctx, provider, before)
                   if _is_bulk_job(job) and is_bulk_count(before) and not ctx.dry_run else None)
    moved = _moved_up(ctx, provider, target, job.op, live) if job.op in ("install", "update") else None
    ran = run_steps(state, job.tool, provider, action.steps, job.op, job.explicit, sink, in_lane,
                    version_check=moved)
    if ran.result != "ok":
        return ran, before
    if not provider.targeted_update:
        with state.lock:
            state.upgraded.add(provider.name)
    done = _after_success(state, job, provider, target, sink, in_lane, retire_first, before, bulk_before)
    if ran.note or ran.warning:
        done = Outcome(done.result, _join(done.note, ran.note), done.after, warning=done.warning or ran.warning)
    return done, before


def _after_system(state: RunState, job: Job, provider: "Provider", target: Target) -> Outcome:
    """Read the installed copy once the full upgrade has settled, without another update."""
    system = state.report.rows[job.system_manager]
    if system.result == "planned":
        return Outcome("planned", "Covered by the planned system upgrade.")
    if system.result == "deferred":
        return Outcome("deferred", system.note)
    if system.result == "skipped":
        return Outcome("skipped", system.note)
    live = _installed(state.ctx, provider, target)
    if live is None or not live.version:
        forget_provider(provider)
        if provider.name == "aur":
            forget_provider(state.ctx.provider("pacman"))
        live = _installed(state.ctx, provider, target)
    if live is None or not live.version:
        return Outcome("unverified", "Could not read the installed version after the system upgrade.", "unknown")
    if system.result == "failed" and live.version == job.before:
        if not _still_needs_update(state, job, provider, target, live.version):
            return Outcome("unchanged", "Covered by the system upgrade.", live.version)
        return Outcome("deferred", "The system upgrade failed before this tool changed.", live.version)
    if live.version != job.before:
        forget(state.ctx, job.tool, target.channel)
    return Outcome("completed", "Covered by the system upgrade.", live.version)


def _post_system_outdated(state: RunState, provider: "Provider") -> Optional[Mapping[str, Latest]]:
    """Read ``provider.outdated(ctx)`` once after a failed system upgrade; None when unsupported or failed."""
    with state.lock:
        if provider.name in state.post_system_outdated:
            return state.post_system_outdated[provider.name]
    outdated_fn = getattr(provider, "outdated", None)
    if outdated_fn is None:
        return None
    from aiup.providers.base import Provider as BaseProvider

    if (isinstance(provider, BaseProvider)
            and "outdated" not in getattr(provider, "__dict__", {})
            and type(provider).outdated is BaseProvider.outdated):
        return None
    try:
        result = outdated_fn(state.ctx)
    except (AttributeError, NotImplementedError, OSError, ValueError, AiupError):
        result = None
    cached: Optional[Mapping[str, Latest]] = dict(result) if isinstance(result, AbcMapping) else None
    with state.lock:
        state.post_system_outdated[provider.name] = cached
    return cached


def _lookup_outdated(rows: Mapping[str, Latest], target: Target, os_name: str) -> Optional[Latest]:
    """Find ``target`` in a provider's ``outdated()`` map."""
    hit = rows.get(target.package)
    if hit is not None:
        return hit
    short = target.package.rsplit("/", 1)[-1]
    if short != target.package:
        hit = rows.get(short)
        if hit is not None:
            return hit
    if os_name == "windows" and rows:
        wanted = target.package.strip().lower()
        for name, row in rows.items():
            if name.lower() == wanted:
                return row
    return None


def _is_newer_entry(current: str, latest: Latest, channel: str) -> Optional[bool]:
    """True when ``latest`` has a pending update over ``current``, False if confirmed current, None if unknown."""
    if latest.managed:
        return False
    if latest.pending and not latest.version:
        return True
    if not latest.version:
        return None
    return version_cmp(current, latest.version, scheme_for(channel)) < 0


_AUR_VCS_SUFFIXES = ("-git", "-hg", "-svn", "-bzr", "-darcs", "-fossil", "-cvs")


def _still_needs_update(state: RunState, job: Job, provider: "Provider", target: Target, current: str) -> bool:
    """True when a tool covered by a failed system upgrade still has a pending update (or status is unknown)."""
    if provider.name == "aur" and target.package.endswith(_AUR_VCS_SUFFIXES):
        return True
    if job.latest is not None:
        verdict = _is_newer_entry(current, job.latest, target.channel)
        if verdict is not None:
            return verdict
    outdated = _post_system_outdated(state, provider)
    if not outdated:
        return True
    hit = _lookup_outdated(outdated, target, state.ctx.os_name)
    if hit is None:
        return False
    verdict = _is_newer_entry(current, hit, target.channel)
    return True if verdict is None else verdict


def _is_bulk_job(job: Job) -> bool:
    """True for bulk package jobs such as ``pkg:mise:*`` or ``pkg:vscode-ext:*``."""
    return job.tool.endswith(":*") or (job.target is not None and job.target.package == "*")


def _bulk_snapshot(ctx: "Context", provider: "Provider", count_label: str) -> Optional[Tuple[Tuple[str, str], ...]]:
    """Sorted ``(name, version)`` pairs for a bulk provider, or None when unreadable."""
    try:
        records = provider.extras(ctx)
    except (AttributeError, OSError, ValueError, NotImplementedError):
        return None
    if records is None:
        return None
    pairs = tuple(sorted((r.name, r.version) for r in records if r.name))
    if not pairs and not count_label.strip().startswith("0 "):
        return None
    return pairs


def _moved_up(ctx: "Context", provider: "Provider", target: Target, op: str,
              live: Optional[Installed]) -> Callable[[], str]:
    """A check for run_steps: the installed version now when it moved up since ``live``, else "".

    For an install with nothing there before, any copy that now reads a
    version counts. An unreadable version on either side never counts.
    """
    def check() -> str:
        if ctx.dry_run:
            return ""
        now = _installed(ctx, provider, target)
        if now is None or not now.version:
            return ""
        if live is None:
            return now.version if op == "install" else ""
        if not live.version or live.version == "unknown":
            return ""
        return now.version if version_cmp(now.version, live.version, scheme_for(target.channel)) > 0 else ""
    return check


def _result_of(outcome: Outcome) -> str:
    return "failed" if outcome.result == "ok" else outcome.result


def _after_success(state: RunState, job: Job, provider: "Provider", target: Target, sink: Sink,
                   in_lane: bool, retired: bool, before: str = "",
                   bulk_before: Optional[Tuple[Tuple[str, str], ...]] = None) -> Outcome:
    ctx = state.ctx
    if ctx.dry_run:
        return Outcome("completed", "", job.before)
    after = _installed(ctx, provider, target)
    if after is None:
        return Outcome("failed", job.tool + " is not found after the " + job.op + ".")
    if not job.package and not job.tool.startswith("usr:"):
        # Install methods are kept per catalog tool; a package's manager and a
        # recipe's id already say how it was installed.
        write_method(ctx, job.tool, target.channel)
    forget(ctx, job.tool, target.channel)
    note = _after_change(state, job, provider, target, after, sink, in_lane)
    if job.retire and not retired:
        removed = retire_copies(state, job, job.retire, sink, in_lane)
        if removed.result == "ok":
            note = _join(note, "Removed the copy from " + retire_label(job.retire) + ".")
        elif removed.result == "cancelled":
            note = _join(note, "Installed; Ctrl-C stopped the removal of the copy from "
                         + retire_label(job.retire) + ".")
        else:
            note = _join(note, "Installed; could not remove the copy from " + retire_label(job.retire) + "."
                         + (" " + removed.note if removed.note else ""))
    after_version = after.version or "unknown"
    result = "completed"
    if _is_bulk_job(job) and is_bulk_count(before) and is_bulk_count(after_version):
        bulk_after = _bulk_snapshot(ctx, provider, after_version)
        if before != after_version:
            result = "updated"
        elif bulk_before is not None and bulk_after is not None:
            result = "updated" if bulk_after != bulk_before else "unchanged"
        elif not provider.bulk_only:
            result = "updated"
        else:
            result = "unchanged"
        if result == "unchanged" and job.action is not None and job.action.note:
            note = _join(job.action.note, note)
    return Outcome(result, note, after_version)


def _after_change(state: RunState, job: Job, provider: "Provider", target: Target, after: Installed,
                  sink: Sink, in_lane: bool) -> str:
    """A provider's ``after_change`` notes; its steps (PATH setup) run but never fail the job."""
    hook: Optional[Callable[..., Tuple[str, Sequence[Step]]]] = getattr(provider, "after_change", None)
    if hook is None:
        return ""
    try:
        note, steps = hook(state.ctx, target, after, job.op)
    except (NotImplementedError, OSError, ValueError):
        return ""
    if steps:
        ran = run_steps(state, job.tool, provider, tuple(steps), job.op, job.explicit, sink, in_lane)
        if ran.result != "ok":
            _log(sink, "PATH setup did not finish (" + ran.result + "); the " + job.op + " itself worked.")
        elif ran.note:
            note = _join(note, ran.note)
    return str(note or "")


def _installed(ctx: "Context", provider: "Provider", target: Target) -> Optional[Installed]:
    try:
        return provider.installed(ctx, target)
    except (OSError, ValueError, NotImplementedError):
        return None


def lock_note(ctx: "Context", provider: "Provider") -> str:
    """A provider's "another manager is running" note (``Provider.lock_held``), or ""."""
    check: Optional[Callable[["Context"], str]] = getattr(provider, "lock_held", None)
    if check is None:
        return ""
    try:
        return str(check(ctx) or "")
    except (OSError, ValueError):
        return ""


def _already_upgraded(state: RunState, provider: "Provider") -> bool:
    with state.lock:
        return provider.name in state.upgraded


# ----- metadata refresh (once per manager per run, at most every 15 minutes) -----------


def _refresh(state: RunState, job: Job, provider: "Provider", sink: Sink, in_lane: bool) -> Outcome:
    ctx = state.ctx
    stamps = ctx.cache.metadata
    with state.lock:
        if provider.name in state.refreshed:
            return _OK
        state.refreshed.add(provider.name)
    if not ctx.refresh and stamps.fresh(provider.name, METADATA_TTL):
        return _OK
    try:
        action = provider.metadata_refresh(ctx)
    except (NotImplementedError, OSError, ValueError):
        return _OK
    if action is None or not action.steps:
        return _OK
    ran = run_steps(state, job.tool, provider, action.steps, "update", job.explicit, sink, in_lane)
    if ran.result == "ok" and not ctx.dry_run:
        stamps.touch(provider.name)
    if ran.result == "failed":
        _log(sink, "Metadata refresh failed for " + provider.name + "; going on with the cached lists.")
        return _OK
    return ran


# ----- retiring old copies ------------------------------------------------------------


def retire_copies(state: RunState, job: Job, copies: Sequence[Copy], sink: Sink, in_lane: bool,
                  stop_on_failure: bool = False) -> Outcome:
    """Remove each old copy with its own manager's remove action.

    Every copy is tried, even after one fails, unless ``stop_on_failure``
    (copies removed before an install: the first failure stops there and
    nothing more is installed). The outcome is ``ok`` only when all of them
    went; otherwise its note gives each copy's reason, and its result is the
    first one that was not ``ok`` (Ctrl-C stops at once).
    """
    reasons: List[str] = []
    first = ""
    for target, installed in copies:
        if state.interrupted:
            return Outcome("cancelled", INTERRUPTED_NOTE)
        where = channel_label(target.channel) + (" at " + installed.path if installed.path else "")
        ran = _retire_one(state, job, target, where, sink, in_lane)
        if ran.result == "cancelled":
            return ran
        if ran.result != "ok":
            first = first or ran.result
            reasons.append(where + ": " + (ran.note or ran.result).rstrip("."))
            if stop_on_failure:
                break
    if not reasons:
        return _OK
    return Outcome(first, "; ".join(reasons) + ".")


def _retire_one(state: RunState, job: Job, target: Target, where: str, sink: Sink, in_lane: bool) -> Outcome:
    ctx = state.ctx
    provider = ctx.provider(target.channel)
    if provider is None:
        return Outcome("failed", channel_label(target.channel) + " is not available to remove it")
    try:
        action = provider.remove(ctx, target)
    except (NotImplementedError, OSError, ValueError) as exc:
        return Outcome("failed", "could not plan the removal: " + str(exc)[:160])
    _log(sink, "Removing the copy from " + where)
    if not action.steps:
        # Never counted as removed: the copy is still there.
        note = action.note or "nothing to run"
        _log(sink, "NOT REMOVED: " + note)
        return Outcome(empty_result(action), "it stays: " + note)
    held = lock_note(ctx, provider)
    if held:
        return Outcome("deferred", held)
    return run_steps(state, job.tool, provider, action.steps, "remove", job.explicit, sink, in_lane)


# ----- steps ----------------------------------------------------------------------------


def run_steps(state: RunState, tool: str, provider: "Provider", steps: Sequence[Step], op: str,
              explicit: bool, sink: Sink, in_lane: bool,
              version_check: Optional[Callable[[], str]] = None) -> Outcome:
    """Run steps in order. ``on_fail="next"`` makes the following step a fallback.

    When a step with ``on_fail="next"`` fails, the next step runs; when it
    works, the fallbacks that follow it are skipped (one for a single
    ``"next"``, the whole chain for ``next, next, ...``). A step with
    ``confirm`` asks its question first; no (the default) skips the action,
    no terminal defers it. Returns ``ok`` (with any notes the steps left), or
    the failed, deferred, skipped or cancelled outcome.

    ``version_check`` (installs and updates) returns the new version when the
    installed one moved up. It runs after every failed step, before any
    fallback: a version that moved up makes the step count as done, with a
    warning ("hermes update exited 1 after updating."), and no fallback runs.
    A fallback that downloads an install script runs only with a terminal;
    without one the tool is deferred. With one it runs as an interactive step
    (stdin, stdout and stderr on the terminal, under the exclusive gate), so
    a prompt in the script reaches the person; its output is not logged. A
    parallel lane never uses the terminal, so there the tool is deferred
    with ``NEEDS_TERMINAL``.
    """
    steps = list(steps)
    index, count = 0, len(steps)
    notes: List[str] = []
    warned = False
    on_terminal = -1    # index of a fallback install script that runs on the terminal
    while index < count:
        if state.interrupted:
            return Outcome("cancelled", INTERRUPTED_NOTE)
        step = steps[index]
        decision = decide(step, provider, op, explicit, state.ctx, tool)
        if not decision.allowed:
            _log(sink, "DEFERRED: " + step.label + ": " + decision.defer_note)
            return Outcome("deferred", decision.defer_note)
        if in_lane and (decision.wrap or step.interactive or step.privilege != "none" or step.confirm):
            # Lanes never prompt; lane_for keeps such jobs in the main lane.
            return Outcome("deferred", NEEDS_TERMINAL)
        if step.confirm:
            refused = _confirm(state, step, sink)
            if refused is not None:
                return refused
        if index == on_terminal:
            _log(sink, "In the terminal now: " + step.label + "; its output is not captured in this log.")
            if state.progress is not None:
                state.progress.clear()
        outcome = run_one(state, tool, step, decision, sink, in_lane, provider, op)
        if index == on_terminal:
            _log(sink, "Back from the terminal: " + step.label + " (" + ("finished" if outcome.result == "ok"
                 else outcome.detail or outcome.result) + "); its output is not in this log.")
        if outcome.result == "failed" and version_check is not None:
            moved = version_check()
            if moved:
                _log(sink, "The version moved up to " + moved + " although " + step.label + " failed; "
                     + "aiup counts it as updated and runs no fallback.")
                outcome = Outcome("ok", _moved_note(step.label, outcome.detail, op))
                warned = True
        if outcome.result == "ok":
            if outcome.note:
                notes.append(outcome.note)
            index += 1
            while index < count and steps[index - 1].on_fail == "next":
                index += 1
            continue
        if outcome.result == "failed" and step.on_fail == "next" and index + 1 < count:
            following = steps[index + 1]
            if following.download and not state.ctx.dry_run:
                if not state.ctx.interactive:
                    _log(sink, "DEFERRED: " + following.label + ": the install script runs only from a terminal")
                    return Outcome("deferred", step.label + " failed; the install script runs only from a"
                                   " terminal. Run aiup only " + tool + " in a terminal.")
                if in_lane:
                    _log(sink, "DEFERRED: " + following.label + ": the install script needs the terminal, which a"
                         " parallel lane never uses. aiup only " + tool + " runs it.")
                    return Outcome("deferred", NEEDS_TERMINAL)
                _tell(state, step.label + " failed; running the install script from " + following.download
                      + " in this terminal.")
                # PowerShell's -NonInteractive would make Read-Host fail even with the terminal.
                argv = tuple(word for word in following.argv if word != "-NonInteractive")
                steps[index + 1] = replace(following, argv=argv, interactive=True)
                on_terminal = index + 1
            _log(sink, "Trying the next way: " + following.label)
            index += 1
            continue
        return outcome
    note = _join(*dict.fromkeys(notes))
    return Outcome("ok", note, warning=warned) if note or warned else _OK


def _moved_note(label: str, detail: str, op: str) -> str:
    """``hermes update exited 1 after updating.``"""
    done = "installing" if op == "install" else "updating"
    if detail.startswith("exit "):
        return label + " exited " + detail[len("exit "):] + " after " + done + "."
    return label + " " + (detail or "failed") + ", but the " + ("install" if op == "install" else "update") \
        + " went through."


def _tell(state: RunState, line: str) -> None:
    """One line on the terminal, above the progress line."""
    if state.progress is not None:
        state.progress.note("  " + line)
    else:
        state.ctx.say("  " + line)


def _confirm(state: RunState, step: Step, sink: Sink) -> Optional[Outcome]:
    """Ask a step's own question. None when the answer is yes."""
    if state.progress is not None and not state.ctx.dry_run:
        state.progress.clear()
    answer = confirm_step(state.ctx, step.confirm)
    if answer == "yes":
        if state.ctx.dry_run:
            _log(sink, "DRY-RUN: would ask: " + step.confirm)
        return None
    if answer == "no-terminal":
        _log(sink, "DEFERRED: " + step.label + ": needs a yes in a terminal: " + step.confirm)
        return Outcome("deferred", "aiup asks first (" + step.confirm + "); run aiup in a terminal")
    _log(sink, "SKIPPED: " + step.label + ": answered no to: " + step.confirm)
    return Outcome("skipped", "Answered no to: " + step.confirm + " Nothing changed.")


def run_one(state: RunState, tool: str, step: Step, decision: PrivilegeDecision, sink: Sink,
            in_lane: bool, provider: Optional["Provider"] = None, op: str = "") -> Outcome:
    """Run one allowed step: download its script if any, run it logged, read the result."""
    ctx = state.ctx
    argv, env = wrapped_argv(decision, step)
    if ctx.dry_run:
        line = redact("DRY-RUN: " + step.label)
        sink.log.write(line)
        if ctx.verbose:
            ctx.say("  " + line)
        return _OK
    folder: Optional[Path] = None
    try:
        if step.download:
            try:
                folder, path = download_installer(ctx, step.download)
            except HostRefused as exc:
                _log(sink, "FAILED: download " + step.download + ": " + str(exc)[:300])
                return Outcome("failed", str(exc)[:300], detail="refused redirect")
            except (NetError, OSError, AiupError) as exc:
                _log(sink, "FAILED: download " + step.download + ": " + str(exc)[:300])
                return Outcome("failed", failure_note("download " + step.download, "no installer", tool),
                               detail="no installer")
            argv, env = _with_file(argv, env, step, str(path))
        return _launch(state, tool, step, decision, argv, env, sink, in_lane, provider, op)
    finally:
        if folder is not None:
            shutil.rmtree(str(folder), ignore_errors=True)


def _with_file(argv: Tuple[str, ...], env: Dict[str, str], step: Step,
               path: str) -> Tuple[Tuple[str, ...], Dict[str, str]]:
    """Put the downloaded file's path where the step says ``{file}``.

    That is an argv part, a step variable, or, under sudo, the ``NAME={file}``
    pair ``wrapped_argv`` put on the command line.
    """
    pairs = {name + "=" + FILE_PLACEHOLDER: name + "=" + path
             for name, value in step.env.items() if value == FILE_PLACEHOLDER}
    argv = tuple(path if part == FILE_PLACEHOLDER else pairs.get(part, part) for part in argv)
    env = {name: (path if value == FILE_PLACEHOLDER else value) for name, value in env.items()}
    return argv, env


def _launch(state: RunState, tool: str, step: Step, decision: PrivilegeDecision, argv: Tuple[str, ...],
            env: Dict[str, str], sink: Sink, in_lane: bool, provider: Optional["Provider"] = None,
            op: str = "") -> Outcome:
    ctx = state.ctx
    _log(sink, "START: " + step.label)
    progress = None if in_lane else state.progress
    on_tick: Optional[Callable[[float], None]] = None
    if progress is not None:
        on_tick = lambda elapsed: progress.tick(step.label, elapsed)  # noqa: E731
    with _hold(state, step, decision, in_lane) as allowed:
        if not allowed:
            return Outcome("cancelled", INTERRUPTED_NOTE)
        # Called directly (not host.run_step) for the per-step idle timeout and
        # process-tree containment. Only a step that may never prompt leaves
        # aiup's process group: sudo, UAC, AUR reviews and Ctrl-C need it.
        # With a terminal there is no idle limit: a child's own prompt there
        # (an installer's sudo on /dev/tty) writes nothing to the pipe.
        contain = bool(step.timeout or step.idle_timeout)
        idle = None if ctx.interactive else step.idle_timeout
        detach = (contain and not ctx.interactive and not step.interactive and not decision.wrap
                  and step.privilege == "none")
        try:
            result = proc.run_step(argv, str(sink.path), echo=sys.stderr if ctx.verbose and not in_lane else None,
                                   timeout=step.timeout, env=env or None, interactive=step.interactive,
                                   cancel=state.cancel, on_tick=on_tick, tick_seconds=1.0, grace=STEP_GRACE,
                                   new_group=detach, stdout_to_stderr=ctx.json_output,
                                   idle_timeout=idle, contain=contain, cwd=step.cwd or None)
        finally:
            forget_provider(provider)
    helper = step.privilege == "helper-sudo" and not ctx.interactive
    sudo_refused = sudo_password_refused(decision.wrap, result.tail, helper)
    if op == "system" or (provider is not None and provider.name == "fwupd" and step.label == "fwupdmgr update"):
        if not sudo_refused and (result.returncode is not None or result.timed_out or result.interrupted):
            with state.lock:
                state.system_started.add(tool)
    if result.interrupted or (in_lane and state.interrupted and not result.ok(step.ok_codes)):
        state.cancel.set()
        _log(sink, "INTERRUPTED: " + step.label)
        return Outcome("cancelled", INTERRUPTED_NOTE)
    meaning = _explain(provider, op, result.returncode if not result.timed_out and not result.error else None)
    if result.ok(step.ok_codes):
        _log(sink, "DONE: " + step.label + (" (" + meaning[1] + ")" if meaning and meaning[1] else ""))
        return Outcome("ok", meaning[1]) if meaning and meaning[1] else _OK
    if sudo_refused:
        _log(sink, "DEFERRED: " + step.label + ": sudo needs a password and there is no terminal")
        return Outcome("deferred", SUDO_NEEDS_TERMINAL)
    if step.privilege == "polkit" and not ctx.interactive and _polkit_refused(result.tail):
        _log(sink, "DEFERRED: " + step.label + ": polkit needs approval and there is no terminal")
        return Outcome("deferred", NEEDS_TERMINAL)
    detail = _detail(result, step)
    _log(sink, "FAILED: " + step.label + " (" + detail + ")" + (": " + result.error if result.error else ""))
    if meaning is not None:
        kind, note = meaning
        if kind and kind != "failed":
            _log(sink, "aiup reads " + detail + " as " + kind + (": " + note if note else ""))
            return Outcome(kind, note, detail=detail)
        if note:
            return Outcome("failed", "Failed: {} ({}: {}). aiup logs {} shows the output.".format(
                step.label, detail, note, tool), detail=detail)
    return Outcome("failed", failure_note(step.label, detail, tool), detail=detail)


_POLKIT_MARKERS = ("not authorized", "org.freedesktop.flatpak", "polkit", "authentication is required")


def _polkit_refused(tail: Tuple[str, ...]) -> bool:
    """True when the output says polkit could not ask for approval (flatpak --noninteractive)."""
    text = "\n".join(tail).lower()
    return any(marker in text for marker in _POLKIT_MARKERS)


def _explain(provider: Optional["Provider"], op: str, code: Optional[int]) -> Optional[Tuple[str, str]]:
    """A provider's ``(result, note)`` for an exit status (``Provider.explain_exit``), or None."""
    if provider is None or code is None or code == 0:
        return None
    try:
        meaning = provider.explain_exit(op, code)
    except (AttributeError, NotImplementedError, ValueError):
        return None
    if meaning is None or len(meaning) != 2:
        return None
    kind, note = str(meaning[0] or ""), str(meaning[1] or "")
    return (kind if kind in EXIT_RESULTS else ""), note


def forget_provider(provider: Optional["Provider"]) -> None:
    """Drop a provider's cached reads after a step that may have changed something."""
    if provider is None:
        return
    try:
        provider.forget()
    except (AttributeError, NotImplementedError, OSError, ValueError):
        pass


def _detail(result: "StepResult", step: Step) -> str:
    """``exit 1``, ``could not start``, ``timed out after 60 minutes`` ..."""
    if result.timed_out:
        if result.stalled and step.idle_timeout:
            return "timed out after " + _minutes(step.idle_timeout) + " without output"
        if step.timeout:
            return "timed out after " + _minutes(step.timeout)
        return "timed out"
    if result.error or result.returncode is None:
        return "could not start"
    return "exit " + str(result.returncode)


def _minutes(seconds: float) -> str:
    count = max(1, int(round(seconds / 60.0)))
    return "1 minute" if count == 1 else str(count) + " minutes"


@contextmanager
def _hold(state: RunState, step: Step, decision: PrivilegeDecision, in_lane: bool) -> Iterator[bool]:
    """Lane steps share the gate; a main step that may use the terminal takes it alone."""
    if in_lane:
        with state.gate.shared(state.cancel) as ok:
            yield ok
        return
    if uses_terminal(step, decision):
        with state.gate.exclusive():
            yield True
        return
    yield True


def uses_terminal(step: Step, decision: PrivilegeDecision) -> bool:
    """True when the step may prompt: interactive, sudo with a terminal, helper-sudo or a UAC prompt.

    helper-sudo steps run a helper (yay, paru) that calls sudo itself, so its
    password prompt needs the terminal too.
    """
    return (step.interactive or decision.wrap == ("sudo",)
            or step.privilege in ("uac-possible", "helper-sudo"))


def _new_private_folder(base: Path, prefix: str) -> Path:
    """A new, empty private folder under ``base`` (``tempfile.mkdtemp`` sets a Windows ACL)."""
    for _ in range(20):
        folder = base / (prefix + secrets.token_hex(8))
        try:
            private_mkdir(folder)
        except FileExistsError:
            continue
        return folder
    raise OSError("could not create a private folder in " + str(base))


def _admin_only_folder() -> Path:
    """A new folder under the Windows Temp folder that only Administrators and SYSTEM can open."""
    from aiup.platform import winacl

    base = Path(winacl.system_temp())
    for _ in range(20):
        folder = base / ("aiup-installer-" + secrets.token_hex(8))
        try:
            winacl.admin_only_dir(str(folder))
        except FileExistsError:
            continue
        return folder
    raise OSError("could not create an admin-only folder in " + str(base))


def _elevated_or_unknown(ctx: "Context") -> bool:
    """True when aiup runs elevated, or when asking the platform failed."""
    try:
        return bool(ctx.platform.is_elevated())
    except Exception:  # noqa: BLE001  any failure means "cannot tell"
        return True


def _installer_folder(ctx: "Context") -> Path:
    """Where an install script waits to run: admin-only when Windows aiup runs elevated or cannot tell.

    When that folder cannot be made, the download is refused (OSError); the
    user's cache is never the fallback for a run that may be elevated.
    """
    if ctx.os_name == "windows" and _elevated_or_unknown(ctx):
        # The user's cache is writable by the same user's normal-rights
        # processes, which could swap the file before the elevated run.
        return _admin_only_folder()
    base = ctx.dirs.cache / "downloads"
    refuse_symlink(base)
    ensure_dir(base)
    return _new_private_folder(base, "installer-")


def _utf8_powershell(raw: Path, path: Path) -> None:
    """Copy ``raw`` to ``path``, adding a UTF-8 byte order mark when the script needs one.

    Windows PowerShell 5.1 reads a .ps1 without a mark as the ANSI code
    page, which garbles any non-ASCII text in a UTF-8 script.
    """
    body = raw.read_bytes()
    if not body.startswith(_BOMS):
        try:
            body.decode("ascii")
        except UnicodeDecodeError:
            try:
                body.decode("utf-8")
                body = _BOMS[0] + body
            except UnicodeDecodeError:
                pass   # not UTF-8: PowerShell's own reading is the best guess
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_BINARY", 0) | getattr(os, "O_NOFOLLOW", 0)
    with os.fdopen(os.open(str(path), flags, 0o600), "wb") as handle:
        handle.write(body)
    raw.unlink()


def download_installer(ctx: "Context", url: str) -> Tuple[Path, Path]:
    """Download an install script into a new private folder. Returns (folder, file).

    The download must end on the URL's own host or an allowed redirect host
    (``net.installer_host_ok``); anything else raises :class:`HostRefused`.
    """
    folder = _installer_folder(ctx)
    windows = ctx.os_name == "windows"
    path = folder / ("installer.ps1" if windows else "installer.sh")
    try:
        if windows:
            raw = folder / "download"
            ctx.net.download(url, raw, pin=True)
            _utf8_powershell(raw, path)
        else:
            ctx.net.download(url, path, pin=True)
    except BaseException:
        shutil.rmtree(str(folder), ignore_errors=True)
        raise
    if os.name != "nt":
        os.chmod(str(path), 0o600)
    return folder, path
