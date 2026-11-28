"""``go install`` binaries (channel ``go``, design doc section 6.3).

Versions come from the binaries themselves (``go version -m``), latest
versions from proxy.golang.org, and updates run ``go install module@latest``.
Go has no uninstall command, so removing deletes the binary from the Go bin
folder.

A plain run leaves local builds alone (``(devel)``, ``go build file.go``).
Modules GOPRIVATE or GONOPROXY name are never looked up on the public proxy
and never updated by aiup; their row says to use ``go install``. When
GOPROXY is off, goes ``direct`` or names another proxy, aiup does not ask
proxy.golang.org either.
"""

from __future__ import annotations

import fnmatch
import os
import re
import threading
import time
from pathlib import Path
from typing import TYPE_CHECKING, Any, Dict, Iterable, List, NamedTuple, Optional, Sequence, Tuple

from aiup.model import Action, Installed, Latest, Ownership, PackageRecord, Step, Target
from aiup.providers.base import Provider
from aiup.providers.script import (
    ALL_OSES, READ_MAX_BYTES, READ_TIMEOUT, empty_action, home, is_windows, path_inside, path_setup_step,
    remove_file_step, which,
)

if TYPE_CHECKING:
    from aiup.engine.context import Context

_INVENTORY_MAX = 8 * 1024 * 1024
_TTL = 60.0
_MAX_PREFIX_TRIES = 4


class Binary(NamedTuple):
    """What ``go version -m`` says about one binary."""

    file: str
    package: str    # path line: the package that was installed
    module: str     # mod line: the module it belongs to
    version: str    # "" for (devel) builds


def package_path(target: Target) -> str:
    """The package path without any ``@version``: aiup always installs ``@latest``."""
    return target.package.split("@", 1)[0]


def binary_name(package: str) -> str:
    """The command ``go install`` makes: the last path element, skipping ``/vN``."""
    parts = [p for p in package.split("/") if p]
    if len(parts) > 1 and parts[-1][:1] == "v" and parts[-1][1:].isdigit():
        parts = parts[:-1]
    return parts[-1] if parts else ""


def go_read(ctx: "Context", argv: Sequence[str], timeout: float = READ_TIMEOUT,
            max_bytes: int = READ_MAX_BYTES) -> Optional[str]:
    """Run a read-only go command; stdout, or None when it failed.

    It runs in the home folder with ``GOTOOLCHAIN=local``, so a go.mod in the
    current folder can never make a read download another Go toolchain.
    """
    try:
        result: Any = ctx.run_read(argv, timeout, max_bytes, cwd=str(home(ctx)), env={"GOTOOLCHAIN": "local"})
    except (OSError, ValueError):
        return None
    if not getattr(result, "ok", False):
        return None
    out = getattr(result, "stdout", "")
    return out if isinstance(out, str) else None


_ENV_KEYS = ("GOBIN", "GOPATH", "GOPRIVATE", "GONOPROXY", "GOPROXY")
_ENV_CACHE: Dict[str, Tuple[float, Dict[str, str]]] = {}
_LOCK = threading.Lock()
PUBLIC_PROXY = "proxy.golang.org"


def go_env(ctx: "Context") -> Dict[str, str]:
    """``go env`` for :data:`_ENV_KEYS` (one read, remembered for a minute); {} without go.

    ``go env`` already merges the environment with ``go env -w`` settings.
    """
    go = which(ctx, "go")
    if not go:
        return {}
    with _LOCK:
        cached = _ENV_CACHE.get(go)
        if cached and time.monotonic() - cached[0] < _TTL:
            return cached[1]
    out = go_read(ctx, (go, "env") + _ENV_KEYS, max_bytes=64 * 1024)
    if out is None:
        found: Dict[str, str] = {}
    else:
        lines = out.splitlines() + [""] * len(_ENV_KEYS)
        found = {key: lines[i].strip() for i, key in enumerate(_ENV_KEYS)}
    with _LOCK:
        _ENV_CACHE[go] = (time.monotonic(), found)
    return found


def bin_dir(ctx: "Context") -> Optional[Path]:
    """``GOBIN``, else the first ``GOPATH`` entry's ``bin``, else ``~/go/bin``."""
    if not which(ctx, "go"):
        return None
    env = go_env(ctx)
    gobin, gopath = env.get("GOBIN", ""), env.get("GOPATH", "").split(os.pathsep)[0]
    if gobin and os.path.isabs(gobin):
        return Path(gobin)
    if gopath and os.path.isabs(gopath):
        return Path(gopath) / "bin"
    return home(ctx) / "go" / "bin"


def _glob_to_fnmatch(pattern: str) -> str:
    """Go's ``path.Match`` negation ``[^...]`` in fnmatch form."""
    return pattern.replace("[^", "[!")


def matches_private(patterns: str, module: str) -> bool:
    """``module.MatchPrefixPatterns``, as ``go help private`` describes.

    ``patterns`` is a comma-separated list of globs. A pattern matches when it
    matches the module path, or a prefix of it ending at a ``/``, with the
    same number of path elements as the pattern.
    """
    elements = module.split("/")
    for raw in patterns.split(","):
        pattern = raw.strip().rstrip("/")
        if not pattern:
            continue
        count = pattern.count("/") + 1
        if len(elements) < count:
            continue
        prefix = "/".join(elements[:count])
        if fnmatch.fnmatchcase(prefix, _glob_to_fnmatch(pattern)):
            return True
    return False


def is_private(ctx: "Context", module: str) -> bool:
    """True when GOPRIVATE or GONOPROXY names ``module``: the public proxy must not be asked."""
    env = go_env(ctx)
    return any(matches_private(env.get(key, ""), module) for key in ("GOPRIVATE", "GONOPROXY"))


def first_proxy(ctx: "Context") -> str:
    """The first ``GOPROXY`` entry Go tries: "off", "direct", a proxy host, or the public proxy."""
    value = go_env(ctx).get("GOPROXY", "")
    if not value:
        return PUBLIC_PROXY
    first = re.split(r"[,|]", value, 1)[0].strip()
    if first in ("off", "direct"):
        return first
    host = re.sub(r"^[a-z]+://", "", first.lower()).split("/", 1)[0]
    return host or PUBLIC_PROXY


def local_build(binary: "Binary") -> bool:
    """A binary built from a local folder: ``(devel)``, no module version, or ``go build file.go``.

    ``go install module@latest`` would replace it with the published copy.
    """
    return not binary.version or binary.package == "command-line-arguments" or not binary.module


def parse_version_m(text: str) -> List[Binary]:
    """Parse ``go version -m`` output for one file or a whole folder."""
    binaries: List[Binary] = []
    current: Optional[List[str]] = None
    for line in text.splitlines():
        if not line.startswith("\t"):
            if current is not None:
                binaries.append(Binary(*current))
            head = line.rsplit(": go", 1)[0] if ": go" in line else ""
            current = [head, "", "", ""] if head else None
            continue
        if current is None:
            continue
        fields = line.strip().split("\t")
        if fields[0] == "path" and len(fields) > 1:
            current[1] = fields[1]
        elif fields[0] == "mod" and len(fields) > 2:
            current[2] = fields[1]
            current[3] = "" if fields[2] == "(devel)" else fields[2].lstrip("v")
    if current is not None:
        binaries.append(Binary(*current))
    return binaries


def read_binary(ctx: "Context", path: str, run_go: bool = True) -> Optional[Binary]:
    """What ``go version -m`` says about one file.

    The build info is read in this process (``detect.files.go_buildinfo``), so
    checking many files starts no process. With ``run_go``, ``go version -m``
    runs for a binary that reader cannot parse (built before Go 1.18).
    """
    go = which(ctx, "go")
    if not go or not os.path.isfile(path):
        return None
    # Imported here so loading the providers does not load the detection package.
    from aiup.detect.files import go_buildinfo

    info = go_buildinfo(path)
    if info is not None:
        package, module, version = info
        return Binary(path, package, module, "" if version == "(devel)" else version.lstrip("v"))
    if not run_go:
        return None
    found = parse_version_m(go_read(ctx, (go, "version", "-m", path)) or "")
    return found[0] if found and found[0].package else None


def _module_candidates(package: str) -> List[str]:
    """The package path, then shorter prefixes (the module may sit higher up)."""
    parts = package.split("/")
    candidates = ["/".join(parts[:end]) for end in range(len(parts), 2, -1)]
    return candidates[:_MAX_PREFIX_TRIES] or [package]


class GoProvider(Provider):
    """Commands installed with ``go install``."""

    name = "go"
    oses = ALL_OSES
    scope = "user"
    lane = "go"
    exclusive = False
    targeted_update = True

    def available(self, ctx: "Context") -> bool:
        return which(ctx, "go") is not None

    def installed(self, ctx: "Context", target: Target) -> Optional[Installed]:
        path = self._binary_path(ctx, target)
        info = read_binary(ctx, path) if path else None
        if info is None or info.package != package_path(target):
            return None
        return Installed(info.version, path, "user", self.name)

    def latest(self, ctx: "Context", target: Target, timeout: float) -> Latest:
        path = self._binary_path(ctx, target)
        info = read_binary(ctx, path) if path else None
        modules = [info.module] if info and info.module else _module_candidates(package_path(target))
        spec = package_path(target) + "@latest"
        if any(is_private(ctx, module) for module in modules + [package_path(target)]):
            # Never ask the public proxy about a private module, and never run its update.
            return Latest("", "go", managed="Private module: update with go install " + spec + ".")
        proxy = first_proxy(ctx)
        if proxy == "off":
            return Latest("", "go", managed="GOPROXY is off here: update with go install " + spec + ".")
        if proxy != PUBLIC_PROXY:
            reason = ("GOPROXY sends module lookups straight to their source here, so aiup does not ask "
                      "proxy.golang.org" if proxy == "direct" else
                      "GOPROXY names another module proxy here, so aiup does not ask proxy.golang.org")
            return Latest("", PUBLIC_PROXY, reason)
        for module in modules:
            version = ctx.net.go_latest(module, timeout)
            if version:
                return Latest(version, PUBLIC_PROXY)
        return Latest("", PUBLIC_PROXY, "the Go module proxy did not answer")

    def install(self, ctx: "Context", target: Target) -> Action:
        return self._install(ctx, target, "install")

    def update(self, ctx: "Context", target: Target) -> Action:
        return self._install(ctx, target, "update")

    def remove(self, ctx: "Context", target: Target) -> Action:
        path = self._binary_path(ctx, target)
        if not path or not os.path.isfile(path):
            return empty_action(target, "remove", "Nothing to remove: " + binary_name(package_path(target)) + " is not in the Go bin folder.")
        step = remove_file_step(ctx, path, "remove " + path)
        return Action(tool=target.package, op="remove", channel=self.name, steps=(step,))

    def owns(self, ctx: "Context", path: str) -> Optional[Ownership]:
        folder = bin_dir(ctx)
        if folder is None or not path_inside(path, str(folder)):
            return None
        # In-process only: ownership checks run for many files, so no process per file.
        info = read_binary(ctx, path, run_go=False)
        return Ownership(self.name, info.package, "exact") if info else None

    def inventory(self, ctx: "Context") -> Iterable[PackageRecord]:
        return tuple(PackageRecord(self.name, b.package, b.version, "user", True, (b.file,))
                     for b in self._binaries(ctx) if b.package)

    def extras(self, ctx: "Context") -> Iterable[PackageRecord]:
        """Binaries a plain run may update: never local builds (see :func:`local_build`)."""
        return tuple(PackageRecord(self.name, b.package, b.version, "user", True, (b.file,))
                     for b in self._binaries(ctx) if b.package and not local_build(b))

    def _binaries(self, ctx: "Context") -> List[Binary]:
        go = which(ctx, "go")
        folder = bin_dir(ctx)
        if not go or folder is None or not folder.is_dir():
            return []
        out = go_read(ctx, (go, "version", "-m", str(folder)), timeout=30.0, max_bytes=_INVENTORY_MAX) or ""
        return parse_version_m(out)

    def _binary_path(self, ctx: "Context", target: Target) -> str:
        folder = bin_dir(ctx)
        name = binary_name(package_path(target))
        if folder is None or not name:
            return ""
        return str(folder / (name + (".exe" if is_windows(ctx) else "")))

    def _install(self, ctx: "Context", target: Target, op: str) -> Action:
        go = which(ctx, "go")
        if not go:
            return empty_action(target, op, "go is not on PATH.")
        spec = package_path(target) + "@latest"
        steps: List[Step] = [Step(argv=(go, "install", spec), label="go install " + spec)]
        folder = bin_dir(ctx)
        setup = path_setup_step(ctx, str(folder)) if folder is not None else None
        if setup is not None:
            steps.append(setup)
        return Action(tool=target.package, op=op, channel=self.name, steps=tuple(steps))
