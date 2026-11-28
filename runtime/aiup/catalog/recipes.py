"""User recipes: a tool the catalog does not know, described in recipes.conf.

The file sits next to preferences.json (``ctx.dirs.config``) and is read only
when ``aiup settings recipes on`` is set, or by an ``aiup recipe`` command.
Each ``[ID]`` block names the commands that read the installed version, read
the newest version (optional) and update the tool. Nothing here runs a shell:
a command is a list of words whose first word is an absolute path.

A recipe runs only when the SHA-256 digest of its normalized block equals the
digest recorded in recipes-approved.json. A new or changed block is asked
about once in a terminal; without a terminal it waits for
``aiup recipe approve ID``.

The rules are shared with macos/aiup, so both read a file the same way: see
docs/recipes.md.
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import stat
import threading
import unicodedata
import uuid
from contextlib import contextmanager
from dataclasses import dataclass
from pathlib import Path, PurePosixPath, PureWindowsPath
from typing import TYPE_CHECKING, Dict, Iterator, List, Mapping, Optional, Sequence, Set, Tuple

from aiup.engine.cache import atomic_write_bytes, atomic_write_text
from aiup.errors import AiupError
from aiup.paths import ensure_dir, home_dir
from aiup.redact import redact

if TYPE_CHECKING:
    from aiup.engine.context import Context
    from aiup.paths import Dirs

RECIPES_FILE = "recipes.conf"
APPROVALS_FILE = "recipes-approved.json"
APPROVALS_SCHEMA = "aiup-recipes-approved-v1"
PREFIX = "usr:"
CHANNEL = "recipe"

MAX_FILE_BYTES = 64 * 1024
MAX_RECIPES = 100
MAX_LINE = 1024
MAX_LABEL = 60
MAX_PATTERN = 200
MAX_VERSION = 100
OUTPUT_LIMIT = 64 * 1024
READ_TIMEOUT = 30.0
DEFAULT_TIMEOUT = 900
MAX_TIMEOUT = 3600

ID_PATTERN = re.compile(r"^[a-z0-9][a-z0-9-]{0,39}$")
_HEADER = re.compile(r"^\[(.*)\]$")
_KEY_LINE = re.compile(r"^([^ \t]+)[ \t]+(.*)$")
_CONTROL = re.compile(r"[\x00-\x1f\x7f-\x9f]")
_REPEAT = re.compile(r"\{([0-9]{1,3})(,([0-9]{1,3})?)?\}")
_DIGEST = re.compile(r"^[0-9a-f]{64}$")
_REPARSE_POINT = 0x400  # FILE_ATTRIBUTE_REPARSE_POINT

KEYS = ("label", "os", "present", "version", "match", "latest", "latest-match", "update", "sudo", "timeout")
REQUIRED = ("label", "os", "present", "version", "match", "update")
COMMAND_KEYS = ("version", "latest", "update")
# Recipe os names and the runtime's names for the same systems.
OS_NAMES = {"linux": "linux", "windows": "windows", "macos": "darwin"}
WRAPPERS = frozenset({
    "sh", "bash", "zsh", "dash", "ksh", "mksh", "fish", "csh", "tcsh", "busybox", "env", "sudo", "doas", "su",
    "pkexec", "runas", "cmd", "powershell", "pwsh", "osascript", "xargs", "nohup", "setsid", "nice", "timeout",
    "stdbuf",
})
_SUFFIXES = (".exe", ".cmd", ".bat", ".ps1")
_ESCAPES = frozenset(".-+()[]\\")

WINDOWS_SUDO = "sudo is not available on Windows; run aiup elevated instead"
DEFERRED_NOTE = "New or changed recipe: approve it with aiup recipe approve {} in a terminal."
OFF_NOTE = "Recipes are off. Turn them on with: aiup settings recipes on"
QUESTION = "Run this recipe?"


class FileRefused(Exception):
    """The whole file is refused; the message says why."""


@dataclass(frozen=True)
class Recipe:
    """One ``[ID]`` block."""

    id: str
    line: int                          # line number of the header
    block: Tuple[str, ...]             # normalized lines, the text the digest covers
    digest: str
    here: bool = True                  # its os list includes this system
    error: str = ""                    # "line N: reason" when the recipe is refused
    label: str = ""
    present: str = ""
    version: Tuple[str, ...] = ()
    match: str = ""
    latest: Tuple[str, ...] = ()
    latest_match: str = ""
    update: Tuple[str, ...] = ()
    sudo: bool = False
    timeout: int = DEFAULT_TIMEOUT

    @property
    def item_id(self) -> str:
        """``usr:ID``, the id in plans, checks and preferences."""
        return PREFIX + self.id

    @property
    def text(self) -> str:
        """The normalized block, one line each, with the final newline."""
        return "\n".join(self.block) + "\n"


@dataclass(frozen=True)
class RecipeFile:
    """What recipes.conf holds."""

    path: Path
    exists: bool = False
    error: str = ""                    # the whole file is refused
    recipes: Tuple[Recipe, ...] = ()

    def get(self, recipe_id: str) -> Optional[Recipe]:
        for recipe in self.recipes:
            if recipe.id == recipe_id:
                return recipe
        return None


def recipes_path(dirs: "Dirs") -> Path:
    return dirs.config / RECIPES_FILE


def approvals_path(dirs: "Dirs") -> Path:
    return dirs.config / APPROVALS_FILE


def valid_id(recipe_id: str) -> bool:
    return bool(ID_PATTERN.fullmatch(recipe_id))


def recipe_id_of(item_id: str) -> str:
    """``pihole`` for ``usr:pihole``; "" when the id is not a valid recipe item id."""
    if not item_id.startswith(PREFIX):
        return ""
    rest = item_id[len(PREFIX):]
    return rest if valid_id(rest) else ""


def os_key(os_name: str) -> str:
    """The recipe os name for a runtime os name (darwin is macos)."""
    for key, name in OS_NAMES.items():
        if name == os_name:
            return key
    return os_name


# ----- reading the file ------------------------------------------------------------


def read_file(path: Path, os_name: str, env: Optional[Mapping[str, str]] = None) -> RecipeFile:
    """The recipes in ``path``. A refused file has ``error`` set and no recipes."""
    try:
        data = _read_safely(path, os_name, os.environ if env is None else env)
    except FileNotFoundError:
        return RecipeFile(path)
    except FileRefused as exc:
        return RecipeFile(path, True, refused_message(path, str(exc)))
    except OSError as exc:
        return RecipeFile(path, True, refused_message(path, "it could not be read: " + _os_reason(exc)))
    try:
        text = data.decode("utf-8")
    except UnicodeDecodeError:
        return RecipeFile(path, True, refused_message(path, "it is not UTF-8 text"))
    try:
        recipes = parse(text, os_name)
    except FileRefused as exc:
        return RecipeFile(path, True, refused_message(path, str(exc)))
    return RecipeFile(path, True, "", recipes)


def refused_message(path: Path, reason: str) -> str:
    return "Recipe file not used: {} ({}).".format(reason, path)


def _os_reason(exc: OSError) -> str:
    return exc.strerror or type(exc).__name__


def _identity(info: os.stat_result) -> Tuple[int, int]:
    return info.st_dev, info.st_ino


def _check_folder(info: os.stat_result) -> None:
    if stat.S_ISLNK(info.st_mode):
        raise FileRefused("its folder is a symbolic link")
    if not stat.S_ISDIR(info.st_mode):
        raise FileRefused("its folder is not a directory")
    getuid = getattr(os, "getuid", None)
    if getuid is not None and info.st_uid != getuid():
        raise FileRefused("its folder is not owned by you")
    if info.st_mode & 0o022:
        raise FileRefused("other users can change its folder; fix it with chmod go-w")


@contextmanager
def _open_folder(folder: Path, os_name: str, create: bool = False) -> Iterator[Optional[int]]:
    if os_name == "windows":
        yield None
        return
    try:
        expected = os.lstat(folder)
    except FileNotFoundError:
        if not create:
            raise
        ensure_dir(folder)
        expected = os.lstat(folder)
    _check_folder(expected)
    try:
        fd = os.open(folder, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    except FileNotFoundError as exc:
        raise FileRefused("its folder changed while it was opened") from exc
    try:
        opened = os.fstat(fd)
        _check_folder(opened)
        if _identity(opened) != _identity(expected):
            raise FileRefused("its folder changed while it was opened")
        yield fd
    finally:
        os.close(fd)


def _file_info(path: Path, os_name: str, env: Mapping[str, str], folder_fd: Optional[int]) -> Optional[os.stat_result]:
    try:
        info = os.lstat(path.name if folder_fd is not None else path, dir_fd=folder_fd)
    except FileNotFoundError:
        return None
    _check_file(info, path, os_name, env)
    return info


def _read_safely(path: Path, os_name: str, env: Mapping[str, str]) -> bytes:
    """The file's bytes after checking its folder and opening the file."""
    with _open_folder(path.parent, os_name) as folder_fd:
        info = _file_info(path, os_name, env, folder_fd)
        if info is None:
            raise FileNotFoundError(path)
        return _read_opened(path, info, os_name, env, folder_fd)


def _read_opened(path: Path, info: os.stat_result, os_name: str, env: Mapping[str, str],
                 folder_fd: Optional[int]) -> bytes:
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_BINARY", 0)
    flags |= getattr(os, "O_NONBLOCK", 0)
    try:
        fd = os.open(path.name if folder_fd is not None else path, flags, dir_fd=folder_fd)
    except FileNotFoundError as exc:
        raise FileRefused("it changed while it was read") from exc
    except OSError as exc:
        raise FileRefused("it could not be opened: " + _os_reason(exc)) from exc
    try:
        opened = os.fstat(fd)
        if _identity(opened) != _identity(info):
            raise FileRefused("it changed while it was read")
        _check_file(opened, path, os_name, env)
        chunks: List[bytes] = []
        size = 0
        while size <= MAX_FILE_BYTES:
            chunk = os.read(fd, MAX_FILE_BYTES + 1 - size)
            if not chunk:
                break
            chunks.append(chunk)
            size += len(chunk)
    finally:
        os.close(fd)
    if size > MAX_FILE_BYTES:
        raise FileRefused("it is larger than 64 KiB")
    return b"".join(chunks)


def _check_file(info: os.stat_result, path: Path, os_name: str, env: Mapping[str, str]) -> None:
    if stat.S_ISLNK(info.st_mode) or getattr(info, "st_file_attributes", 0) & _REPARSE_POINT:
        raise FileRefused("it is a symbolic link")
    if not stat.S_ISREG(info.st_mode):
        raise FileRefused("it is not a regular file")
    if info.st_size > MAX_FILE_BYTES:
        raise FileRefused("it is larger than 64 KiB")
    if os_name == "windows":
        if not _inside(path, home_dir("windows", env)):
            raise FileRefused("it is outside your user profile folder")
        return
    getuid = getattr(os, "getuid", None)
    if getuid is not None and info.st_uid != getuid():
        raise FileRefused("it is not owned by you")
    if info.st_mode & 0o022:
        raise FileRefused("other users can change it; fix it with chmod go-w")


def _inside(path: Path, folder: Path) -> bool:
    try:
        child = os.path.normcase(os.path.realpath(str(path)))
        parent = os.path.normcase(os.path.realpath(str(folder)))
        return os.path.commonpath([child, parent]) == parent
    except (OSError, ValueError):
        return False


# ----- parsing -----------------------------------------------------------------------


def _trim(line: str) -> str:
    return line.rstrip(" \t")


def _skipped(line: str) -> bool:
    """A blank line or a comment."""
    rest = line.lstrip(" \t")
    return not rest or rest.startswith("#")


def parse(text: str, os_name: str) -> Tuple[Recipe, ...]:
    """Every recipe in the text. Raises FileRefused for a whole-file error."""
    if "\0" in text:
        raise FileRefused("it is not UTF-8 text")
    lines = text.removeprefix("\ufeff").replace("\r\n", "\n").split("\n")
    if lines and lines[-1] == "":
        lines.pop()
    for number, line in enumerate(lines, 1):
        if not line.isascii() and any(unicodedata.category(char) == "Cf" or char in "\u2028\u2029"
                                      for char in line):
            raise FileRefused("line {} has hidden or direction-changing characters".format(number))
    blocks: List[Tuple[str, int, List[Tuple[int, str]]]] = []
    for number, raw in enumerate(lines, 1):
        if len(raw) > MAX_LINE:
            raise FileRefused("line {} is longer than {} characters".format(number, MAX_LINE))
        line = _trim(raw)
        if _skipped(line):
            continue
        header = _HEADER.match(line.strip(" \t"))
        if header is not None:
            recipe_id = header.group(1)
            if not valid_id(recipe_id):
                raise FileRefused("line {}: [{}] is not a valid recipe ID".format(number, _shown(recipe_id)))
            blocks.append((recipe_id, number, [(number, line)]))
            if len(blocks) > MAX_RECIPES:
                raise FileRefused("it holds more than {} recipes".format(MAX_RECIPES))
            continue
        if not blocks:
            raise FileRefused("line {} comes before the first [ID] header".format(number))
        blocks[-1][2].append((number, line))
    counts: Dict[str, int] = {}
    for recipe_id, _, _ in blocks:
        counts[recipe_id] = counts.get(recipe_id, 0) + 1
    recipes: List[Recipe] = []
    for recipe_id, number, body in blocks:
        block = tuple(line for _, line in body)
        digest = hashlib.sha256(("\n".join(block) + "\n").encode("utf-8")).hexdigest()
        recipe = _build(recipe_id, number, block, digest, body[1:], os_name)
        if counts[recipe_id] > 1:
            recipe = Recipe(recipe_id, number, block, digest, error="line {}: the ID {} is used more than once".format(
                number, recipe_id))
        recipes.append(recipe)
    return tuple(recipes)


def _shown(text: str) -> str:
    return _CONTROL.sub("?", text)[:60]


def _build(recipe_id: str, number: int, block: Tuple[str, ...], digest: str,
           body: Sequence[Tuple[int, str]], os_name: str) -> Recipe:
    values: Dict[str, Tuple[int, str]] = {}
    first_error = ""
    for line_number, line in body:
        found = _KEY_LINE.match(line.lstrip(" \t"))
        if found is None:
            key, value = line.strip(" \t"), ""
        else:
            key, value = found.group(1), found.group(2)
        # Every line is still read after an error, so a later os line can mark the recipe as another system's.
        reason = ""
        if key not in KEYS:
            reason = "unknown key " + _shown(key)
        elif key in values:
            reason = key + " is set twice"
        elif not value:
            reason = key + " needs a value"
        else:
            values[key] = (line_number, value)
        if reason and not first_error:
            first_error = "line {}: {}".format(line_number, reason)
    base = Recipe(recipe_id, number, block, digest)
    oses = values.get("os")
    if oses is not None:
        names, reason = _os_list(oses[1])
        if reason:
            return _refused(base, oses[0], reason)
        if os_key(os_name) not in names:
            return Recipe(recipe_id, number, block, digest, here=False)
    if first_error:
        return Recipe(recipe_id, number, block, digest, error=first_error)
    for key in REQUIRED:
        if key not in values:
            return _refused(base, number, key + " is missing")
    if "latest" in values and "latest-match" not in values:
        return _refused(base, values["latest"][0], "latest needs latest-match")
    if "latest-match" in values and "latest" not in values:
        return _refused(base, values["latest-match"][0], "latest-match needs latest")
    return _checked(base, values, os_name)


def _refused(base: Recipe, line_number: int, reason: str) -> Recipe:
    return Recipe(base.id, base.line, base.block, base.digest, error="line {}: {}".format(line_number, reason))


def _os_list(value: str) -> Tuple[Tuple[str, ...], str]:
    names: List[str] = []
    for part in value.split(","):
        name = part.strip(" \t")
        if name not in OS_NAMES:
            return (), "os must list linux, windows or macos, separated by commas"
        names.append(name)
    return tuple(names), ""


def _checked(base: Recipe, values: Mapping[str, Tuple[int, str]], os_name: str) -> Recipe:
    """The recipe with its values, or with the first value error."""
    line, label = values["label"]
    if len(label) > MAX_LABEL or _CONTROL.search(label):
        return _refused(base, line, "label must be 1 to {} printable characters".format(MAX_LABEL))
    line, present = values["present"]
    if _CONTROL.search(present) or not absolute_path(present, os_name):
        return _refused(base, line, "present must be an absolute path")
    commands: Dict[str, Tuple[str, ...]] = {}
    for key in COMMAND_KEYS:
        if key not in values:
            continue
        line, value = values[key]
        argv, reason = split_command(value, os_name)
        if reason:
            return _refused(base, line, key + " " + reason)
        commands[key] = argv
    for key in ("match", "latest-match"):
        if key in values:
            line, value = values[key]
            reason = pattern_error(value)
            if reason:
                return _refused(base, line, key + " " + reason)
    sudo = False
    if "sudo" in values:
        line, value = values["sudo"]
        if value not in ("yes", "no"):
            return _refused(base, line, "sudo must be yes or no")
        sudo = value == "yes"
        if sudo and os_name == "windows":
            return _refused(base, line, WINDOWS_SUDO)
    timeout = DEFAULT_TIMEOUT
    if "timeout" in values:
        line, value = values["timeout"]
        if not re.match(r"^[0-9]{1,4}$", value) or not 1 <= int(value) <= MAX_TIMEOUT:
            return _refused(base, line, "timeout must be a number of seconds from 1 to {}".format(MAX_TIMEOUT))
        timeout = int(value)
    recipe = Recipe(base.id, base.line, base.block, base.digest, label=label, present=present,
                    version=commands["version"], match=values["match"][1], latest=commands.get("latest", ()),
                    latest_match=values["latest-match"][1] if "latest-match" in values else "",
                    update=commands["update"], sudo=sudo, timeout=timeout)
    if not os.path.exists(present):
        return recipe
    for key in COMMAND_KEYS:
        argv = commands.get(key)
        if argv:
            reason = program_error(argv[0])
            if reason:
                return _refused(base, values[key][0], key + " " + reason)
    return recipe


def absolute_path(path: str, os_name: str) -> bool:
    if os_name == "windows":
        return bool(re.match(r"^[A-Za-z]:[\\/]", path)) or path.startswith("\\\\")
    return path.startswith("/")


def base_name(path: str, os_name: str) -> str:
    """The program's name for the wrapper rule: lowercased, without .exe, .cmd, .bat or .ps1."""
    name = (PureWindowsPath(path).name if os_name == "windows" else PurePosixPath(path).name).lower()
    if os_name == "windows":
        name = name.rstrip(". ")
    for suffix in _SUFFIXES:
        if name.endswith(suffix):
            return name[:-len(suffix)]
    return name


def split_command(value: str, os_name: str) -> Tuple[Tuple[str, ...], str]:
    """The words of a command value, or ((), reason).

    Spaces and tabs separate words; a double quote starts or ends a quoted
    part, where spaces and tabs are kept. Nothing else is special: no
    escapes, variables, ``~``, globbing, pipes or redirection.
    """
    words: List[str] = []
    current: List[str] = []
    in_word = quoted = False
    for char in value:
        if char == '"':
            quoted = not quoted
            in_word = True
            continue
        if char in " \t" and not quoted:
            if in_word:
                words.append("".join(current))
                current, in_word = [], False
            continue
        current.append(char)
        in_word = True
    if quoted:
        return (), "has a double quote that is not closed"
    if in_word:
        words.append("".join(current))
    if not words:
        return (), "is empty"
    if any(_CONTROL.search(word) for word in words):
        return (), "has a control character"
    if not absolute_path(words[0], os_name):
        return (), "must start with an absolute path to a program"
    if base_name(words[0], os_name) in WRAPPERS:
        return (), "must not start with a shell or a wrapper such as " + base_name(words[0], os_name)
    return tuple(words), ""


def program_error(path: str) -> str:
    """Why the first word of a command cannot run, or "" (checked once the tool is present)."""
    if not os.path.isfile(path):
        return "names a program that does not exist: " + path
    real = os.path.realpath(path)
    os_name = "windows" if os.name == "nt" else "posix"
    if base_name(real, os_name) in WRAPPERS:
        return "names a link to a shell or a wrapper: " + path
    return ""


def pattern_error(pattern: str) -> str:
    """Why a match pattern is outside the allowed subset, or ""."""
    if len(pattern) > MAX_PATTERN:
        return "is longer than {} characters".format(MAX_PATTERN)
    if _CONTROL.search(pattern):
        return "has a control character"
    if not pattern.isascii():
        return "must use only ASCII characters"
    if "|" in pattern:
        return "uses alternation, which is not allowed"
    groups = depth = 0
    previous = "start"   # start | atom | repeat | open | anchor
    i, size = 0, len(pattern)
    while i < size:
        char = pattern[i]
        if char == "\\":
            if i + 1 >= size:
                return "ends with a backslash"
            if pattern[i + 1] not in _ESCAPES:
                return "uses an escape that is not allowed: \\" + pattern[i + 1]
            i, previous = i + 2, "atom"
            continue
        if char == "[":
            end = _bracket_end(pattern, i)
            if end < 0 or not _bracket_ranges_ok(pattern[i + 1:end]):
                return "has a bracket expression that is not allowed or not closed"
            i, previous = end + 1, "atom"
            continue
        if char == "(":
            if pattern.startswith("(?", i):
                return "uses (? syntax, which is not allowed"
            groups, depth, previous, i = groups + 1, depth + 1, "open", i + 1
            continue
        if char == ")":
            if depth == 0:
                return "has a ) without a ("
            if previous == "open":
                return "has an empty group"
            depth, previous, i = depth - 1, "atom", i + 1
            continue
        if char in "*+?":
            if previous != "atom":
                return "has a {} that does not follow something to repeat".format(char)
            previous, i = "repeat", i + 1
            continue
        if char == "{":
            repeat = _REPEAT.match(pattern, i)
            if repeat is None:
                return "has a { that is not a repeat count such as {2} or {1,3}"
            if previous != "atom":
                return "has a repeat count that does not follow something to repeat"
            low = int(repeat.group(1))
            high = int(repeat.group(3)) if repeat.group(3) else low
            if high > 255 or low > high:
                return "has a repeat count outside 0 to 255"
            previous, i = "repeat", repeat.end()
            continue
        previous = "anchor" if char in "^$" else "atom"
        i += 1
    if depth:
        return "has a ( without a )"
    if groups != 1:
        return "must have exactly one ( ) group"
    try:
        re.compile(pattern)
    except re.error as exc:
        return "is not a valid pattern: " + str(exc)
    return ""


def _bracket_end(pattern: str, start: int) -> int:
    """The index of the ``]`` that closes the bracket expression at ``start``, or -1."""
    i = start + 1
    if pattern.startswith("^", i):
        i += 1
    if i < len(pattern) and pattern[i] == "]":
        i += 1
    while i < len(pattern):
        char = pattern[i]
        if char == "]":
            return i
        if char in "\\[":
            return -1
        i += 1
    return -1


def _bracket_ranges_ok(body: str) -> bool:
    body = body.removeprefix("^")
    if any(pair in body for pair in ("&&", "~~", "||", "--")):
        return False
    i, last = 0, len(body) - 1
    while i <= last:
        if body[i] == "-" and i not in (0, last):
            return False
        # Consume both ends of a range so neither can be reused in another range.
        i += 3 if i + 2 <= last and body[i + 1] == "-" else 1
    return True


def find_version(stdout: str, stderr: str, pattern: str) -> str:
    """Group 1 of the first line of the output that matches, cleaned; "" when none does."""
    text = (stdout + ("\n" if stdout and not stdout.endswith("\n") else "") + stderr)[:OUTPUT_LIMIT]
    try:
        compiled = re.compile(pattern)
    except re.error:
        return ""
    for line in text.replace("\r\n", "\n").split("\n"):
        found = compiled.search(line)
        if found is not None:
            value = _CONTROL.sub("", found.group(1) or "").strip(" \t")
            return redact(value)[:MAX_VERSION]
    return ""


# ----- approvals -----------------------------------------------------------------------


def _parse_approvals(data: bytes) -> Dict[str, str]:
    try:
        parsed = json.loads(data.decode("utf-8"))
    except (ValueError, RecursionError) as exc:
        raise FileRefused("it is not a valid approvals file") from exc
    if not isinstance(parsed, dict) or parsed.get("schema") != APPROVALS_SCHEMA:
        raise FileRefused("it is not a valid approvals file")
    approved = parsed.get("approved")
    if not isinstance(approved, dict):
        raise FileRefused("it is not a valid approvals file")
    return {key: value for key, value in approved.items()
            if isinstance(key, str) and valid_id(key) and isinstance(value, str) and _DIGEST.fullmatch(value)}


def read_approvals(dirs: "Dirs", os_name: str) -> Dict[str, str]:
    """Recorded digests by recipe ID. A missing, unsafe or damaged file approves nothing."""
    try:
        return _parse_approvals(_read_safely(approvals_path(dirs), os_name, os.environ))
    except (FileRefused, OSError):
        return {}


def _file_stamp(info: Optional[os.stat_result]) -> Optional[Tuple[int, int, int, int, int]]:
    if info is None:
        return None
    return info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns


def _replace_approvals(path: Path, data: object, original: Optional[os.stat_result], os_name: str,
                       folder_fd: Optional[int]) -> None:
    raw = (json.dumps(data, indent=2) + "\n").encode("utf-8")
    if len(raw) > MAX_FILE_BYTES:
        raise FileRefused("it would be larger than 64 KiB")
    if folder_fd is None:
        if _file_stamp(_file_info(path, os_name, os.environ, None)) != _file_stamp(original):
            raise FileRefused("it changed while it was read")
        atomic_write_bytes(path, raw)
        return

    # Keep the temp file and the replacement in the directory we opened and checked.
    temp = "." + path.name + "." + uuid.uuid4().hex + ".next"
    fd = os.open(temp, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600, dir_fd=folder_fd)
    try:
        with os.fdopen(fd, "wb") as handle:
            os.fchmod(handle.fileno(), 0o600)
            handle.write(raw)
            handle.flush()
            os.fsync(handle.fileno())
        folder = os.lstat(path.parent)
        _check_folder(folder)
        current = _file_info(path, os_name, os.environ, folder_fd)
        if _identity(folder) != _identity(os.fstat(folder_fd)) or _file_stamp(current) != _file_stamp(original):
            raise FileRefused("it changed while it was read")
        os.replace(temp, path.name, src_dir_fd=folder_fd, dst_dir_fd=folder_fd)
    finally:
        try:
            os.unlink(temp, dir_fd=folder_fd)
        except FileNotFoundError:
            pass


def write_approval(dirs: "Dirs", os_name: str, recipe: Recipe) -> None:
    """Record the recipe's digest (re-reads the file first, so other approvals stay)."""
    path = approvals_path(dirs)
    env = os.environ
    try:
        if os_name == "windows" and not _inside(path, home_dir("windows", env)):
            raise FileRefused("it is outside your user profile folder")
        with _open_folder(path.parent, os_name, create=True) as folder_fd:
            info = _file_info(path, os_name, env, folder_fd)
            approved = {} if info is None else _parse_approvals(_read_opened(path, info, os_name, env, folder_fd))
            approved[recipe.id] = recipe.digest
            data = {"schema": APPROVALS_SCHEMA, "approved": dict(sorted(approved.items()))}
            _replace_approvals(path, data, info, os_name, folder_fd)
    except (AiupError, FileRefused, OSError) as exc:
        reason = _os_reason(exc) if isinstance(exc, OSError) else str(exc)
        raise AiupError("Recipe approvals not written: {} ({}).".format(reason, path)) from exc


def status(recipe: Recipe, approved: Mapping[str, str]) -> str:
    """other OS, error: REASON, approved, changed or new."""
    if not recipe.here:
        return "other OS"
    if recipe.error:
        return "error: " + recipe.error
    known = approved.get(recipe.id)
    if known == recipe.digest:
        return "approved"
    return "changed" if known else "new"


# ----- the template for aiup recipe add ------------------------------------------------


def template(recipe_id: str, os_name: str) -> str:
    """A block for ``aiup recipe add``: only the header, label and os are live."""
    windows = os_name == "windows"
    program = "C:\\Program Files\\Example\\example.exe" if windows else "/usr/local/bin/example"
    quoted = '"' + program + '"' if windows else program
    lines = [
        "",
        "[" + recipe_id + "]",
        "label    " + recipe_id,
        "os       " + os_key(os_name),
        "# Remove the # in front of each line you need, then run: aiup recipe approve " + recipe_id,
        "# present  " + program,
        "# version  " + quoted + " --version",
        "# match    ([0-9][0-9.]*)",
        "# latest   " + quoted + " --latest-version",
        "# latest-match ([0-9][0-9.]*)",
        "# update   " + quoted + " --update",
    ]
    if not windows:
        lines.append("# sudo     no")
    lines.append("# timeout  900")
    return "\n".join(lines) + "\n"


def append_template(path: Path, recipe_id: str, os_name: str) -> None:
    """Add a template block for ``recipe_id`` to the file, creating it (mode 600) when needed.

    Raises AiupError when the ID is invalid or taken, or the file is refused.
    """
    if not valid_id(recipe_id):
        raise AiupError("Not a valid recipe ID: use 1 to 40 lowercase letters, digits and dashes, "
                        "starting with a letter or digit.")
    try:
        data = _read_safely(path, os_name, os.environ)
    except FileNotFoundError:
        data = b""
    except FileRefused as exc:
        raise AiupError(refused_message(path, str(exc))) from exc
    except OSError as exc:
        raise AiupError(refused_message(path, "it could not be read: " + _os_reason(exc))) from exc
    try:
        text = data.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise AiupError(refused_message(path, "it is not UTF-8 text")) from exc
    try:
        recipes = parse(text, os_name)
    except FileRefused as exc:
        raise AiupError(refused_message(path, str(exc))) from exc
    if any(recipe.id == recipe_id for recipe in recipes):
        raise AiupError("A recipe named " + recipe_id + " is already in " + str(path) + ".")
    if len(recipes) >= MAX_RECIPES:
        raise AiupError("The recipe file already holds {} recipes: {}".format(MAX_RECIPES, path))
    has_text = bool(text.removeprefix("\ufeff"))
    if has_text and not text.endswith("\n"):
        text += "\n"
    block = template(recipe_id, os_name)
    if not has_text:
        block = block.lstrip("\n")
    new_text = text + block
    if len(new_text.encode("utf-8")) > MAX_FILE_BYTES:
        raise AiupError("The recipe file would be larger than 64 KiB: " + str(path))
    atomic_write_text(path, new_text)


# ----- one process's view: the file, the approvals and the questions -------------------


class _Session:
    """recipes.conf and the approvals, read once per process."""

    def __init__(self) -> None:
        self.lock = threading.RLock()
        self.file: Optional[RecipeFile] = None
        self.approved: Optional[Dict[str, str]] = None
        self.answered: Set[str] = set()
        self.questions = False
        self.reported = False


_SESSION = _Session()


def allow_questions(allowed: bool) -> None:
    """The command line sets this for a plain run, ``aiup only`` and ``aiup check``."""
    _SESSION.questions = allowed


def enabled(ctx: "Context") -> bool:
    return getattr(ctx.settings, "recipes", "off") == "on"


def current(ctx: "Context") -> RecipeFile:
    """recipes.conf as this process read it (read on first use)."""
    with _SESSION.lock:
        if _SESSION.file is None:
            _SESSION.file = read_file(recipes_path(ctx.dirs), ctx.os_name)
        return _SESSION.file


def approvals(ctx: "Context") -> Dict[str, str]:
    with _SESSION.lock:
        if _SESSION.approved is None:
            _SESSION.approved = read_approvals(ctx.dirs, ctx.os_name)
        return dict(_SESSION.approved)


def forget() -> None:
    """Read the file and the approvals again on next use (after ``aiup recipe add``)."""
    with _SESSION.lock:
        _SESSION.file = None
        _SESSION.approved = None


def report_problems(ctx: "Context") -> None:
    """Say once per process that the file or some recipes were refused."""
    with _SESSION.lock:
        if _SESSION.reported:
            return
        _SESSION.reported = True
    loaded = current(ctx)
    if loaded.error:
        ctx.say("aiup: " + loaded.error)
        return
    for recipe in loaded.recipes:
        if recipe.here and recipe.error:
            ctx.say("aiup: recipe {} refused: {}".format(recipe.id, recipe.error))


def is_approved(ctx: "Context", recipe: Recipe) -> bool:
    return approvals(ctx).get(recipe.id) == recipe.digest


def runnable(ctx: "Context", recipe_id: str) -> Optional[Recipe]:
    """The recipe when its commands may run now: on, loaded, here, no error, approved, present."""
    if not enabled(ctx):
        return None
    recipe = current(ctx).get(recipe_id)
    if recipe is None or not recipe.here or recipe.error or not is_approved(ctx, recipe):
        return None
    if not os.path.exists(recipe.present):
        return None
    return recipe


def approve(ctx: "Context", recipe: Recipe) -> None:
    """Record the digest in the file and in this process."""
    write_approval(ctx.dirs, ctx.os_name, recipe)
    with _SESSION.lock:
        if _SESSION.approved is not None:
            _SESSION.approved[recipe.id] = recipe.digest


def ask(ctx: "Context", recipe: Recipe, known: Optional[str] = None) -> bool:
    """Show the block and ask once; a yes records the digest. Ctrl-C is raised again."""
    from aiup.engine.privilege import ask_yes_no

    with _SESSION.lock:
        if recipe.id in _SESSION.answered:
            return is_approved(ctx, recipe)
        _SESSION.answered.add(recipe.id)
    known = approvals(ctx).get(recipe.id) if known is None else known
    ctx.say("")
    ctx.say("  {} recipe {} in {}:".format("Changed" if known else "New", recipe.id, current(ctx).path))
    for line in recipe.block:
        ctx.say("    " + line)
    if ask_yes_no(ctx, QUESTION) != "yes":
        return False
    approve(ctx, recipe)
    return True


def ask_in_run(ctx: "Context", recipe: Recipe) -> bool:
    """A plain run, ``aiup only`` or ``aiup check`` asks about a new or changed recipe.

    Asks only when the command line allowed questions, in a terminal, outside
    a dry run. Returns True when the recipe is approved now.
    """
    if is_approved(ctx, recipe):
        return True
    if not _SESSION.questions or not ctx.interactive or ctx.dry_run:
        return False
    try:
        return ask(ctx, recipe)
    except AiupError as exc:
        ctx.say(exc.render())
        return False
